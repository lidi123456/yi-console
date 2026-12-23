//! A single client connection: read JSON-RPC requests line by line and dispatch them, while forwarding the hub's broadcasts to this connection.

use crate::adapters::AdapterCmd;
use crate::hub::{CreateParams, Hub};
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

/// Resolve masked ("********") API credentials for `agents.accounts.test` only when `base_url`
/// matches the saved account configuration, preventing secret transplantation to a different URL.
fn resolve_account_test_config(
    cfg: &mut ApiKeyConfig,
    saved: Option<&ApiKeyConfig>,
) -> Result<()> {
    let has_masked = cfg.api_key == "********"
        || cfg.auth_token == "********"
        || cfg.extra_env.values().any(|v| v == "********");
    if !has_masked {
        return Ok(());
    }
    let Some(saved) = saved else {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Please enter an API Key or Auth Token",
        )
        .into());
    };
    if saved.base_url.trim() != cfg.base_url.trim() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Base URL changed; please re-enter the API Key or Auth Token",
        )
        .into());
    }
    let extra_env_mutated = cfg.extra_env.iter().any(|(raw_k, v)| {
        let k = raw_k.trim();
        if k.is_empty() || v == "********" {
            return false;
        }
        saved.extra_env.get(k).map(String::as_str) != Some(v.as_str())
    });
    if extra_env_mutated {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Environment overrides changed; please re-enter the API Key or Auth Token",
        )
        .into());
    }
    if cfg.api_key == "********" {
        cfg.api_key = saved.api_key.clone();
    }
    if cfg.auth_token == "********" {
        cfg.auth_token = saved.auth_token.clone();
    }
    for (k, v) in &mut cfg.extra_env {
        if v == "********" {
            *v = saved.extra_env.get(k).cloned().unwrap_or_default();
        }
    }
    Ok(())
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
                ) || req.method.starts_with("relay.")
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

#[derive(Debug, PartialEq, Eq)]
enum HistoryAgentFilter {
    All,
    Agent(AgentId),
    Empty,
}

/// Parse an optional `agent` / `tool` filter for `history.list`, distinguishing:
/// - absent/empty -> `All` (list all supported agents)
/// - syntactically valid `AgentId` (built-in or `acp:<slug>`) -> `Agent(aid)`
/// - legacy bare `"acp"` or non-AI workspace kind (`shell`/`files`/`browser`) -> `Empty`
/// - malformed filter string -> `INVALID_PARAMS` (`session.unknownTool`)
fn parse_history_list_filter(p: &Value) -> Result<HistoryAgentFilter> {
    let Some(raw) = raw_agent_or_tool(p) else {
        return Ok(HistoryAgentFilter::All);
    };
    if raw == "acp" {
        return Ok(HistoryAgentFilter::Empty);
    }
    if let Some(k) = ToolKind::parse(raw) {
        return Ok(match AgentId::from_tool_kind(k, None) {
            Some(aid) => HistoryAgentFilter::Agent(aid),
            None => HistoryAgentFilter::Empty,
        });
    }
    if let Ok(aid) = AgentId::try_new(raw) {
        return Ok(HistoryAgentFilter::Agent(aid));
    }
    Err(AppError::coded(
        error_codes::INVALID_PARAMS,
        "session.unknownTool",
        format!("Unknown tool: {raw}"),
    )
    .param("tool", raw)
    .param("agent", raw)
    .into())
}

fn parse_review_target(p: &Value) -> Result<Option<crate::review_service::ReviewTarget>> {
    use crate::review_service::ReviewTarget;
    let raw_agent = p["agent"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let raw_tool = p["tool"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let raw_acp = p["acpAgentId"].as_str().map(str::trim).filter(|s| !s.is_empty());

    let parse_one = |raw: &str| -> Result<ReviewTarget> {
        if raw == "acp" {
            return Ok(ReviewTarget::AnyCustomAcp);
        }
        if matches!(raw, "shell" | "files" | "browser") {
            return Ok(ReviewTarget::Unsupported(raw.to_string()));
        }
        if let Ok(aid) = AgentId::try_new(raw) {
            return Ok(ReviewTarget::Agent(aid));
        }
        Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "session.unknownTool",
            format!("Unknown tool: {raw}"),
        )
        .param("tool", raw)
        .param("agent", raw)
        .into())
    };

    let combined = match (raw_agent, raw_tool) {
        (Some(a), Some(t)) => {
            let ta = parse_one(a)?;
            let tt = parse_one(t)?;
            if ta == tt {
                Some(ta)
            } else {
                match (ta, tt) {
                    (ReviewTarget::Agent(id), ReviewTarget::AnyCustomAcp)
                    | (ReviewTarget::AnyCustomAcp, ReviewTarget::Agent(id))
                        if id.is_custom_acp() =>
                    {
                        Some(ReviewTarget::Agent(id))
                    }
                    _ => {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "session.conflictingAgent",
                            format!("Conflicting target fields: agent `{a}` does not match tool `{t}`"),
                        )
                        .into());
                    }
                }
            }
        }
        (Some(a), None) => Some(parse_one(a)?),
        (None, Some(t)) => Some(parse_one(t)?),
        (None, None) => None,
    };

    if let Some(acp) = raw_acp {
        let custom_id = AgentId::custom_acp(acp).map_err(|_| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.unknownTool",
                format!("Unknown tool: {acp}"),
            )
            .param("tool", acp)
            .param("agent", acp)
        })?;
        return match combined {
            None | Some(ReviewTarget::AnyCustomAcp) => Ok(Some(ReviewTarget::Agent(custom_id))),
            Some(ReviewTarget::Agent(id)) if id == custom_id => Ok(Some(ReviewTarget::Agent(id))),
            Some(ReviewTarget::Agent(id)) => {
                let msg = if let Some(s) = id.custom_acp_slug() {
                    format!("Conflicting custom ACP agent IDs: `{s}` vs `{acp}`")
                } else {
                    format!("acpAgentId `{acp}` cannot be combined with `{}`", id.as_str())
                };
                Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.conflictingAgent",
                    msg,
                )
                .into())
            }
            Some(ReviewTarget::Unsupported(name)) => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.conflictingAgent",
                format!("acpAgentId `{acp}` cannot be combined with `{name}`"),
            )
            .into()),
        };
    }

    Ok(combined)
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
    let limit = p["limit"].as_u64().unwrap_or(500) as usize;
    let hub2 = hub.clone();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let mut out = String::with_capacity(256);
        let _ = write!(&mut out, "{{\"id\":{id},\"result\":{{\"events\":");
        let (has_more, max_seq) = hub2.append_backlog_tail_json(&sid, before, limit, &mut out)?;
        // Trailing `hasMore` + `maxSeq` let `ClientHub` splice `events` into `subscribe` with zero JSON parsing.
        let _ = write!(&mut out, ",\"hasMore\":{has_more},\"maxSeq\":{max_seq}}}}}");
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
    use methods::*;
    Ok(match method {
        HELLO => {
            let hub2 = hub.clone();
            let (agent_list, tools, acp_list) = tokio::task::spawn_blocking(move || {
                // Single unified detection pass populates the hub's registry cache; legacy projections reuse it.
                let agent_list = agents(&hub2, false);
                let tools = tools(&hub2, false);
                let acp_list = acp_agents(&hub2, false);
                (agent_list, tools, acp_list)
            })
            .await?;
            serde_json::to_value(HelloResult {
                protocol: PROTOCOL_VERSION,
                daemon_version: DAEMON_VERSION.into(),
                hostname: gethostname::gethostname().to_string_lossy().to_string(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
                home: crate::paths::home().display().to_string(),
                agents: agent_list,
                tools,
                acp_agents: acp_list,
                build_time: build_time(),
            })?
        }
        PING => json!({ "ok": true }),
        AGENTS_DETECT => {
            let hub2 = hub.clone();
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    crate::tools::fix_path();
                    agents(&hub2, true)
                })
                .await?,
            )?
        }
        TOOLS_DETECT => {
            let hub2 = hub.clone();
            // Rebuild PATH first so tools installed after the daemon started are found
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    crate::tools::fix_path();
                    tools(&hub2, true)
                })
                .await?,
            )?
        }
        ACP_AGENTS => {
            let hub2 = hub.clone();
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    crate::tools::fix_path();
                    acp_agents(&hub2, true)
                })
                .await?,
            )?
        }
        AGENTS_CUSTOM_TEST | ACP_TEST => {
            let raw = p
                .get("config")
                .or_else(|| p.get("agent"))
                .cloned()
                .unwrap_or_else(|| p.clone());
            let mut draft: AcpAgentConfig = serde_json::from_value(raw)?;
            let settings = hub.settings.read().unwrap().clone();
            crate::acp_agents::resolve_for_test(&mut draft, &settings)?;
            let (res, commands) =
                crate::agents::custom_acp::probe::test_acp_agent_with_commands(&draft).await;
            if res.ok && !draft.id.trim().is_empty() {
                if let Some(saved) = crate::acp_agents::find(&settings, draft.id.trim()) {
                    if saved.command == draft.command && saved.args == draft.args {
                        if !res.models.is_empty() {
                            hub.apply_refreshed_models_with_scope(
                                ToolKind::Acp,
                                Some(&saved.id),
                                &res.models,
                                None,
                            );
                        }
                        if !commands.is_empty() {
                            if let Ok(aid) = AgentId::custom_acp(&saved.id) {
                                hub.save_probed_tool_commands(&aid, &commands, None);
                            }
                        }
                    }
                }
            }
            serde_json::to_value(res)?
        }
        COMPUTER_USE_STATUS => hub.desktop.status_checked(p["sessionId"].as_str()).await,
        COMPUTER_USE_TARGETS => serde_json::to_value(hub.desktop.targets().await?)?,
        SESSION_COMPUTER_USE => {
            hub.computer_use(s(&p, "sessionId")?, s(&p, "action")?).await?
        }
        // Handled in serve_conn, which knows the peer and its process id
        COMPUTER_USE_MCP => return Err(AppError::forbidden("server.desktopProxyLocalOnly", "Desktop proxy accepts local connections only").into()),
        BROWSER_USE_STATUS => hub.browser_status(p["sessionId"].as_str()),
        SESSION_BROWSER_USE => hub.browser_use(s(&p, "sessionId")?, s(&p, "action")?, &p).await?,
        BROWSER_VIEW_INPUT => {
            let events = p["events"].as_array().cloned().unwrap_or_default();
            hub.browsers.input(s(&p, "sessionId")?, &events).await?;
            Value::Null
        }
        BROWSER_INSPECT_TOGGLE => {
            let sid = s(&p, "sessionId")?.to_string();
            let enabled = p["enabled"].as_bool().unwrap_or(false);
            hub.browsers.inspect_toggle(&sid, enabled).await?
        }
        BROWSER_INSPECT_PICK => {
            let sid = s(&p, "sessionId")?.to_string();
            let x = p["x"].as_f64().unwrap_or(0.0);
            let y = p["y"].as_f64().unwrap_or(0.0);
            hub.browsers.inspect_pick(&sid, x, y).await?
        }
        BROWSER_PROFILES_LIST => {
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || hub2.list_browser_profiles()).await??;
            serde_json::to_value(list)?
        }
        BROWSER_PROFILES_CREATE => {
            let clone_src = p["cloneFrom"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let hub2 = hub.clone();
            let p2 = p.clone();
            let v = tokio::task::spawn_blocking(move || hub2.create_browser_profile(&p2)).await??;
            if let Some(src) = clone_src.as_deref() {
                hub.browsers.snapshot_live_cookies_to_clone(src, &v.profile.id).await;
            }
            serde_json::to_value(v)?
        }
        BROWSER_PROFILES_UPDATE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            let p2 = p.clone();
            let v = tokio::task::spawn_blocking(move || hub2.update_browser_profile(&id, &p2)).await??;
            serde_json::to_value(v)?
        }
        BROWSER_PROFILES_DELETE => {
            let id = s(&p, "id")?.to_string();
            let force = p["force"].as_bool().unwrap_or(false);
            hub.delete_browser_profile(&id, force).await?;
            Value::Null
        }
        BROWSER_SESSION_UPDATE => {
            let sid = s(&p, "sessionId")?.to_string();
            let info = hub.update_browser_session_for_peer(&sid, &p, local).await?;
            serde_json::to_value(info)?
        }
        BROWSER_SESSION_TABS => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.browser_session_tabs(&sid, &p).await?
        }
        BROWSER_SESSION_COOKIES => {
            let sid = if p["profileId"].as_str().is_some_and(|x| !x.trim().is_empty()) {
                p["sessionId"].as_str().unwrap_or("").to_string()
            } else {
                s(&p, "sessionId")?.to_string()
            };
            hub.browser_session_cookies(&sid, &p).await?
        }
        BROWSER_SESSION_CLEAR_DATA => {
            let sid = if p["profileId"].as_str().is_some_and(|x| !x.trim().is_empty()) {
                p["sessionId"].as_str().unwrap_or("").to_string()
            } else {
                s(&p, "sessionId")?.to_string()
            };
            hub.browser_session_clear_data(&sid, &p).await?
        }
        BROWSER_SESSION_DOWNLOADS => {
            let sid = if p["profileId"].as_str().is_some_and(|x| !x.trim().is_empty()) {
                p["sessionId"].as_str().unwrap_or("").to_string()
            } else {
                s(&p, "sessionId")?.to_string()
            };
            hub.browser_session_downloads(&sid, &p).await?
        }
        BROWSER_SESSION_DEVTOOLS => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.browser_session_devtools(&sid).await?
        }
        BROWSER_BOOKMARKS_LIST => {
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || hub2.list_browser_bookmarks()).await??;
            serde_json::to_value(list)?
        }
        BROWSER_BOOKMARKS_CREATE => {
            let hub2 = hub.clone();
            let p2 = p.clone();
            let bm = tokio::task::spawn_blocking(move || hub2.create_browser_bookmark(&p2)).await??;
            serde_json::to_value(bm)?
        }
        BROWSER_BOOKMARKS_UPDATE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            let p2 = p.clone();
            let bm = tokio::task::spawn_blocking(move || hub2.update_browser_bookmark(&id, &p2)).await??;
            serde_json::to_value(bm)?
        }
        BROWSER_BOOKMARKS_DELETE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.delete_browser_bookmark(&id)).await??;
            Value::Null
        }
        BROWSER_USE_MCP => return Err(AppError::forbidden("server.browserProxyLocalOnly", "Browser proxy accepts local connections only").into()),
        MEMORY_MCP => return Err(AppError::forbidden("server.memoryProxyLocalOnly", "Memory proxy accepts local connections only").into()),
        MEMORY_LIST => {
            let h = hub.clone();
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let pkey = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let settings = hub.settings.read().unwrap().memory.clone();
            let snap = tokio::task::spawn_blocking(move || h.memories.store.list(cwd.as_deref(), pkey.as_deref())).await?;
            let mut val = serde_json::to_value(snap)?;
            val["settings"] = serde_json::to_value(settings)?;
            val
        }
        MEMORY_GET => {
            let h = hub.clone();
            let scope: MemoryScope = serde_json::from_value(p["scope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
            })?;
            let pkey = p["projectKey"].as_str().map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let id = s(&p, "id")?.to_string();
            let entry = tokio::task::spawn_blocking(move || h.memories.store.get(scope, pkey.as_deref(), cwd.as_deref(), &id)).await??;
            serde_json::to_value(entry)?
        }
        MEMORY_SAVE => {
            let h = hub.clone();
            let scope: MemoryScope = serde_json::from_value(p["scope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
            })?;
            let project_key = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let id = s(&p, "id")?.trim().to_string();
            let prev_id = p["prevId"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let title = p["title"].as_str().map(str::to_string);
            let description = p["description"].as_str().map(str::to_string);
            let mode: Option<MemoryMode> = if p["mode"].is_null() {
                None
            } else {
                Some(serde_json::from_value(p["mode"].clone()).map_err(|_| {
                    AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidMode", "Invalid mode (expected on-demand or always)")
                })?)
            };
            let tags: Option<Vec<String>> = p["tags"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            let content = p["content"]
                .as_str()
                .ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: content").param("param", "content")
                })?
                .to_string();
            let out = tokio::task::spawn_blocking(move || {
                h.memories.store.save(crate::memory::store::SaveInput {
                    scope,
                    project_key,
                    cwd,
                    id,
                    prev_id,
                    title,
                    description,
                    mode,
                    tags,
                    content,
                })
            })
            .await??;
            hub.memory_changed();
            json!({ "entry": out.entry, "undoId": out.undo_id })
        }
        MEMORY_DELETE => {
            let h = hub.clone();
            let scope: MemoryScope = serde_json::from_value(p["scope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
            })?;
            let pkey = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let id = s(&p, "id")?.trim().to_string();
            let out = tokio::task::spawn_blocking(move || h.memories.store.delete(scope, pkey.as_deref(), cwd.as_deref(), &id)).await??;
            hub.memory_changed();
            json!({ "undoId": out.undo_id })
        }
        MEMORY_MOVE => {
            let h = hub.clone();
            let from_scope: MemoryScope = serde_json::from_value(p["fromScope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.invalidParam", "Invalid parameter: fromScope").param("param", "fromScope")
            })?;
            let from_key = p["fromProjectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let id = s(&p, "id")?.trim().to_string();
            let to_scope: MemoryScope = serde_json::from_value(p["toScope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.invalidParam", "Invalid parameter: toScope").param("param", "toScope")
            })?;
            let to_key = p["toProjectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let new_id = p["newId"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let out = tokio::task::spawn_blocking(move || {
                h.memories.store.move_entry(
                    from_scope,
                    from_key.as_deref(),
                    &id,
                    to_scope,
                    to_key.as_deref(),
                    cwd.as_deref(),
                    new_id.as_deref(),
                )
            })
            .await??;
            hub.memory_changed();
            json!({ "entry": out.entry, "undoId": out.undo_id })
        }
        MEMORY_UNDO => {
            let h = hub.clone();
            let undo_id = s(&p, "undoId")?.trim().to_string();
            let out = tokio::task::spawn_blocking(move || h.memories.store.undo(&undo_id)).await??;
            hub.memory_changed();
            json!({ "ok": true, "action": out.action, "scope": out.scope, "projectKey": out.project_key, "id": out.id })
        }
        MEMORY_RESOLVE_PENDING => {
            let h = hub.clone();
            let pending_id = s(&p, "pendingId")?.trim().to_string();
            let approve = p["approve"].as_bool().unwrap_or(false);
            let scope_override: Option<MemoryScope> = if p["scope"].is_null() {
                None
            } else {
                Some(serde_json::from_value(p["scope"].clone()).map_err(|_| {
                    AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
                })?)
            };
            let project_key_override = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let id_override = p["id"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let title_override = p["title"].as_str().map(str::to_string);
            let description_override = p["description"].as_str().map(str::to_string);
            let mode_override: Option<MemoryMode> = if p["mode"].is_null() {
                None
            } else {
                Some(serde_json::from_value(p["mode"].clone()).map_err(|_| {
                    AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidMode", "Invalid mode (expected on-demand or always)")
                })?)
            };
            let tags_override: Option<Vec<String>> = p["tags"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            let content_override = p["content"].as_str().map(str::to_string);
            let entry = tokio::task::spawn_blocking(move || {
                h.memories.store.resolve_pending(
                    &pending_id,
                    approve,
                    scope_override,
                    project_key_override,
                    id_override,
                    title_override,
                    description_override,
                    mode_override,
                    tags_override,
                    content_override,
                )
            })
            .await??;
            hub.memory_changed();
            json!({ "ok": true, "entry": entry })
        }
        MEMORY_PREVIEW => {
            let h = hub.clone();
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let pkey = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let settings = hub.settings.read().unwrap().memory.clone();
            let preview = tokio::task::spawn_blocking(move || {
                h.memories
                    .store
                    .build_l0_preview(cwd.as_deref(), pkey.as_deref(), &settings, false)
            })
            .await?;
            serde_json::to_value(preview)?
        }
        CONSOLE_RESOLVE_CONFIRM => {
            let confirm_id = s(&p, "confirmId")?.trim().to_string();
            let approve = p["approve"].as_bool().unwrap_or(false);
            hub.console_mcp.resolve_confirm(hub, &confirm_id, approve).await?
        }
        CONSOLE_PENDING_CONFIRMS => {
            let sid = p["sessionId"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            serde_json::to_value(hub.console_mcp.list_pending_confirms(sid))?
        }
        REVIEW_FINDINGS_GET => {
            let h = hub.clone();
            let sid = s(&p, "sessionId")?.trim().to_string();
            tokio::task::spawn_blocking(move || {
                crate::review_service::get_review_snapshot(&h, &sid)
                    .map(|snap| crate::review_service::snapshot_to_json(&snap))
            })
            .await??
        }
        REVIEW_FINDING_RESOLVE => {
            let h = hub.clone();
            let sid = s(&p, "sessionId")?.trim().to_string();
            let finding_id = s(&p, "findingId")?.trim().to_string();
            let status = s(&p, "status")?.trim().to_string();
            let note = p["note"].as_str().unwrap_or("").to_string();
            let ref_id = p["refId"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::review_service::resolve_finding(
                    &h,
                    &sid,
                    &finding_id,
                    &status,
                    &note,
                    ref_id.as_deref(),
                    "user",
                )
            })
            .await??
        }
        REVIEW_START => {
            let h = hub.clone();
            let parent_session_id = s(&p, "parentSessionId")?.trim().to_string();
            let agent = parse_review_target(&p)?;
            let str_vec = |k: &str| -> Vec<String> {
                p[k].as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default()
            };
            let input = crate::review_service::StartReviewInput {
                parent_session_id,
                scope: p["scope"].as_str().map(str::to_string),
                uncommitted_filter: p["uncommittedFilter"].as_str().map(str::to_string),
                base: p["base"].as_str().map(str::to_string),
                target: p["target"].as_str().map(str::to_string),
                include_uncommitted: p["includeUncommitted"].as_bool(),
                commits: str_vec("commits"),
                range: p["range"].as_str().map(str::to_string),
                excluded_files: str_vec("excludedFiles"),
                agent,
                model: p["model"].as_str().map(str::to_string),
                effort: p["effort"].as_str().map(str::to_string),
                account_id: p["accountId"].as_str().map(str::to_string),
                permission_mode: p["permissionMode"].as_str().map(str::to_string),
                focus: p["focus"].as_str().map(str::to_string),
                ai_dispatched: false,
            };
            let (session, meta) = tokio::task::spawn_blocking(move || {
                crate::review_service::start_review(&h, input)
            })
            .await??;
            json!({ "session": session, "reviewMeta": meta })
        }
        MEMORY_SCAN_IMPORT => {
            let h = hub.clone();
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let (candidates, project) = tokio::task::spawn_blocking(move || {
                h.memories.store.scan_import_with_agents(cwd.as_deref(), h.agents.builtins())
            })
            .await?;
            json!({ "candidates": candidates, "project": project })
        }
        MEMORY_IMPORT => {
            let h = hub.clone();
            let items = p["items"]
                .as_array()
                .cloned()
                .ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: items").param("param", "items")
                })?;
            let (imported, skipped) = tokio::task::spawn_blocking(move || -> Result<(usize, usize)> {
                let mut imported = 0usize;
                let mut skipped = 0usize;
                for it in items {
                    let scope: MemoryScope = serde_json::from_value(it["scope"].clone()).unwrap_or(MemoryScope::Project);
                    let project_key = it["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
                    let cwd = it["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
                    let id = it["id"].as_str().unwrap_or("").trim().to_string();
                    let overwrite = it["overwrite"].as_bool().unwrap_or(false);
                    if id.is_empty() {
                        skipped += 1;
                        continue;
                    }
                    if !overwrite && h.memories.store.get(scope, project_key.as_deref(), cwd.as_deref(), &id).is_ok() {
                        skipped += 1;
                        continue;
                    }
                    let title = it["title"].as_str().map(str::to_string);
                    let description = it["description"].as_str().map(str::to_string);
                    let mode: Option<MemoryMode> = if it["mode"].is_null() {
                        None
                    } else {
                        serde_json::from_value(it["mode"].clone()).ok()
                    };
                    let tags: Option<Vec<String>> = it["tags"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
                    let content = it["content"].as_str().unwrap_or("").to_string();
                    if content.trim().is_empty() {
                        skipped += 1;
                        continue;
                    }
                    h.memories.store.save(crate::memory::store::SaveInput {
                        scope,
                        project_key,
                        cwd,
                        id,
                        prev_id: None,
                        title,
                        description,
                        mode,
                        tags,
                        content,
                    })?;
                    imported += 1;
                }
                Ok((imported, skipped))
            })
            .await??;
            if imported > 0 {
                hub.memory_changed();
            }
            json!({ "imported": imported, "skipped": skipped })
        }
        MEMORY_REBIND_PROJECT => {
            let h = hub.clone();
            let project_key = s(&p, "projectKey")?.trim().to_string();
            let cwd = std::path::PathBuf::from(s(&p, "cwd")?);
            let info = tokio::task::spawn_blocking(move || h.memories.store.rebind_project(&project_key, &cwd)).await??;
            hub.memory_changed();
            serde_json::to_value(info)?
        }
        SESSION_LIST => {
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || hub2.list()).await?;
            serde_json::to_value(list)?
        }
        SESSION_CREATE => {
            let mut params: CreateParams = serde_json::from_value(p)?;
            let create_target = params
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(params.tool.trim());
            if !local && ToolKind::parse(create_target) == Some(ToolKind::Browser) {
                if params.browser_engine == Some(BrowserEngine::Native) {
                    return Err(AppError::unsupported(
                        "browser.remoteNativeUnsupported",
                        "Remote hosts only support Host Chrome (CDP) browser mode",
                    )
                    .into());
                }
                params.browser_engine = Some(BrowserEngine::Cdp);
            }
            let clone_src = params
                .browser_clone_from
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let lock_agent_key = SessionKind::parse(create_target, params.acp_agent_id.as_deref())
                .ok()
                .and_then(|kind| match kind {
                    SessionKind::Agent(aid) => Some(aid.as_str().to_string()),
                    _ => None,
                });
            let _import_guard = if let (Some(rid), Some(agent_key)) = (
                params
                    .resume_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                lock_agent_key,
            ) {
                if !params.side_chat
                    && params.parent_id.is_none()
                    && params.handoff_from.is_none()
                {
                    Some(hub.lock_external_import(&agent_key, rid).await)
                } else {
                    None
                }
            } else {
                None
            };
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.create(params)).await??;
            if let (Some(src), Some(dst)) = (clone_src.as_deref(), info.browser.as_ref().map(|b| b.profile_id.as_str())) {
                hub.browsers.snapshot_live_cookies_to_clone(src, dst).await;
            }
            serde_json::to_value(info)?
        }
        SESSION_SUBSCRIBE => {
            let sid = s(&p, "sessionId")?.to_string();
            // Register the subscription before fetching the backlog; events in between may be duplicated, and clients dedupe by seq
            if let Some(subs) = subs {
                subs.lock().unwrap().insert(sid);
            }
            subscribe_backlog(hub, &p).await?
        }
        SESSION_STATUS_LINE => {
            let sid = s(&p, "sessionId")?;
            crate::statusline::query(hub, sid, p["git"].as_bool().unwrap_or(true)).await?
        }
        SESSION_HISTORY => {
            let sid = s(&p, "sessionId")?.to_string();
            let before = p["beforeSeq"].as_i64();
            let limit = p["limit"].as_u64().unwrap_or(500) as usize;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                let (events, more) = hub2.backlog_tail(&sid, before, limit)?;
                Ok(json!({ "events": events, "hasMore": more }))
            })
            .await??
        }
        SESSION_USER_MESSAGES => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                let items = hub2.user_messages(&sid)?;
                Ok(json!({ "items": items }))
            })
            .await??
        }
        SESSION_UNSUBSCRIBE => {
            let sid = s(&p, "sessionId")?;
            if let Some(subs) = subs {
                subs.lock().unwrap().remove(sid);
            }
            Value::Null
        }
        SESSION_SEND => {
            let sid = s(&p, "sessionId")?.to_string();
            let text = p["text"].as_str().unwrap_or("").to_string();
            let images: Vec<crate::hub::IncomingImage> =
                serde_json::from_value(p["images"].clone()).unwrap_or_default();
            if text.trim().is_empty() && images.is_empty() {
                return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.messageEmpty", "Message cannot be empty").into());
            }
            let queue = p["queue"].as_bool().unwrap_or(false);
            let delivery: yi_proto::SendDelivery = p
                .get("delivery")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(yi_proto::SendDelivery::Auto);
            let origin = p["origin"].as_str().filter(|o| !o.is_empty()).map(|o| o.chars().take(32).collect::<String>());
            if from_client_rpc && origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.reservedOrigin",
                    "Reserved origin `schedule` cannot be set via session.send",
                )
                .into());
            }
            let human_takeover = from_client_rpc && origin.is_none();
            let reads = read_sessions(&p);
            if hub.info(&sid).is_ok_and(|i| i.computer_use) {
                hub.desktop
                    .refresh_window_cache_if_stale(std::time::Duration::from_secs(2))
                    .await;
            }
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                hub2.send_with_delivery(&sid, &text, images, queue, delivery, origin, reads, human_takeover)
            })
            .await??;
            Value::Null
        }
        SESSION_QUEUE => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            // resume / sendNow may start the tool process, like session.send
            tokio::task::spawn_blocking(move || hub2.queue_action(&sid, &p)).await??
        }
        SESSION_INTERRUPTED => {
            let sid = s(&p, "sessionId")?.to_string();
            let action = s(&p, "action")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.interrupted_action(&sid, &action)).await??;
            Value::Null
        }
        SESSION_SET_PERMISSION_MODE => {
            let sid = s(&p, "sessionId")?.to_string();
            let mode = s(&p, "mode")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_permission_mode(&sid, &mode)).await??;
            Value::Null
        }
        SESSION_COMMANDS => {
            let sid = s(&p, "sessionId")?.to_string();
            let cmds = hub.session_commands_async(&sid).await?;
            serde_json::to_value(cmds)?
        }
        SESSION_SET_MODE => {
            let mode: SessionMode = serde_json::from_value(p["mode"].clone())
                .map_err(|_| AppError::coded(error_codes::INVALID_PARAMS, "session.unknownMode", "Unknown session mode"))?;
            hub.set_mode(s(&p, "sessionId")?, mode).await?;
            Value::Null
        }
        SESSION_AUTO_RESUME => {
            let sid = s(&p, "sessionId")?.to_string();
            let action = s(&p, "action")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.auto_resume_action(&sid, &action)).await??;
            Value::Null
        }
        SESSION_SCHEDULES_LIST => {
            let sid = p["sessionId"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || {
                hub2.schedules.list(&hub2, sid.as_deref())
            })
            .await??;
            serde_json::to_value(list)?
        }
        SESSION_SCHEDULES_CREATE => {
            let sid = s(&p, "sessionId")?.to_string();
            let prompt = s(&p, "prompt")?.to_string();
            let overlap = crate::scheduler::parse_overlap_policy(p["overlapPolicy"].as_str())?;
            let max_runs = match p.get("maxRuns") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.invalidMaxRuns",
                                "`maxRuns` must be a positive integer",
                            )
                        })?,
                ),
            };
            let input = crate::scheduler::CreateScheduleInput {
                session_id: sid,
                name: p["name"].as_str().map(str::to_string),
                prompt,
                cron: p["cron"].as_str().map(str::to_string),
                delay_seconds: p["delaySeconds"].as_i64(),
                run_at: p.get("runAt").filter(|v| !v.is_null()).cloned(),
                overlap_policy: overlap,
                max_runs,
                expires_at: p.get("expiresAt").filter(|v| !v.is_null()).cloned(),
                enabled: p["enabled"].as_bool(),
                created_by: "user".into(),
            };
            let hub2 = hub.clone();
            let out = tokio::task::spawn_blocking(move || hub2.schedules.create(&hub2, input))
                .await??;
            json!({
                "schedule": out.schedule,
                "warnings": out.warnings,
                "hostTimezone": out.host_timezone,
            })
        }
        SESSION_SCHEDULES_UPDATE => {
            let id = s(&p, "id")?.to_string();
            let overlap = crate::scheduler::parse_overlap_policy(p["overlapPolicy"].as_str())?;
            let max_runs = match p.get("maxRuns") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => Some(Some(
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.invalidMaxRuns",
                                "`maxRuns` must be a positive integer or null",
                            )
                        })?,
                )),
            };
            let expires_at = match p.get("expiresAt") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => Some(Some(v.clone())),
            };
            let input = crate::scheduler::UpdateScheduleInput {
                id,
                name: p["name"].as_str().map(str::to_string),
                prompt: p["prompt"].as_str().map(str::to_string),
                cron: p["cron"].as_str().map(str::to_string),
                delay_seconds: p["delaySeconds"].as_i64(),
                run_at: p.get("runAt").filter(|v| !v.is_null()).cloned(),
                overlap_policy: overlap,
                enabled: p["enabled"].as_bool(),
                max_runs,
                expires_at,
            };
            let hub2 = hub.clone();
            let sched = tokio::task::spawn_blocking(move || hub2.schedules.update(&hub2, input))
                .await??;
            serde_json::to_value(sched)?
        }
        SESSION_SCHEDULES_DELETE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            let deleted = tokio::task::spawn_blocking(move || hub2.schedules.delete(&hub2, &id))
                .await??;
            serde_json::to_value(deleted)?
        }
        SESSION_SCHEDULES_RUN_NOW => {
            let id = s(&p, "id")?.to_string();
            let run = hub.schedules.run_now(&hub, &id).await?;
            serde_json::to_value(run)?
        }
        SESSION_SCHEDULES_RUNS => {
            let id = s(&p, "id")
                .or_else(|_| s(&p, "scheduleId"))?
                .to_string();
            let limit = p["limit"].as_u64().unwrap_or(20).clamp(1, 200) as usize;
            let hub2 = hub.clone();
            let runs = tokio::task::spawn_blocking(move || hub2.schedules.runs(&hub2, &id, limit))
                .await??;
            serde_json::to_value(runs)?
        }
        SESSION_SCHEDULES_PREVIEW => {
            let input = crate::scheduler::PreviewScheduleInput {
                cron: p["cron"].as_str().map(str::to_string),
                delay_seconds: p["delaySeconds"].as_i64(),
                run_at: p.get("runAt").filter(|v| !v.is_null()).cloned(),
                count: p["count"].as_u64().map(|n| n as usize),
            };
            let hub2 = hub.clone();
            let preview = tokio::task::spawn_blocking(move || hub2.schedules.preview(input))
                .await??;
            serde_json::to_value(preview)?
        }
        SETTINGS_UI_LANG => {
            let lang = s(&p, "lang")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_ui_lang(&lang)).await??;
            Value::Null
        }
        SESSION_PIN => {
            let sid = s(&p, "sessionId")?.to_string();
            let pinned = p["pinned"].as_bool().unwrap_or(true);
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.pin(&sid, pinned)).await??;
            Value::Null
        }
        SIDEBAR_ORDER_GET => {
            let hub2 = hub.clone();
            let order = tokio::task::spawn_blocking(move || hub2.get_sidebar_order()).await??;
            serde_json::to_value(order)?
        }
        SIDEBAR_ORDER_SET => {
            let params: SidebarOrderSetParams = serde_json::from_value(p)?;
            let hub2 = hub.clone();
            let order = tokio::task::spawn_blocking(move || hub2.set_sidebar_order(params)).await??;
            serde_json::to_value(order)?
        }
        SEARCH_MESSAGES => {
            let q = s(&p, "query")?.trim().to_string();
            if q.is_empty() {
                return Ok(json!([]));
            }
            let limit = p["limit"].as_u64().unwrap_or(50).min(200) as usize;
            let role = match p["role"].as_str().unwrap_or("all") {
                "user" => SearchMessageRole::User,
                "assistant" => SearchMessageRole::Assistant,
                _ => SearchMessageRole::All,
            };
            let permit = hub
                .search_gate
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| anyhow::anyhow!("search gate closed"))?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                hub2.search_with_role(&q, role, limit)
            })
            .await??
        }
        SEARCH_SESSIONS => {
            let q = s(&p, "query")?.trim().to_string();
            if q.is_empty() {
                return Ok(json!([]));
            }
            let limit = p["limit"].as_u64().unwrap_or(50).min(100) as usize;
            let scope = match p["scope"].as_str().unwrap_or("host") {
                "all" => SearchSessionScope::All,
                _ => SearchSessionScope::Host,
            };
            let permit = hub
                .search_gate
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| anyhow::anyhow!("search gate closed"))?;
            let hub2 = hub.clone();
            let hits = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                hub2.search_sessions(&q, scope, limit)
            })
            .await??;
            serde_json::to_value(hits)?
        }
        GIT_CHANGES => {
            let cwd = s(&p, "cwd")?.to_string();
            let with_diff = p["diff"].as_bool().unwrap_or(true);
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::changes_with(&cwd, with_diff, only.as_deref())).await??
        }
        GIT_STATUS => {
            let cwd = s(&p, "cwd")?;
            let start_gen = hub.worktree_sync_gen();
            let val = crate::statusline::git_info(cwd).await.unwrap_or(Value::Null);
            if let Some(branch) = val["branch"].as_str() {
                hub.sync_worktree_branch_for_cwd_if_fresh(cwd, branch, start_gen);
            }
            val
        }
        GIT_WORKTREE_ADD => {
            let cwd = s(&p, "cwd")?.to_string();
            let auto_name = p["autoName"].as_bool().unwrap_or(false);
            let name = p["name"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            if !auto_name && name.is_none() {
                s(&p, "name")?;
            }
            let branch = p["branch"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
            let branch_slug = p["branchSlug"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            let base = p["base"].as_str().map(str::to_string);
            let existing_branch = p["existingBranch"].as_bool().unwrap_or(false);
            let prepare_env = p["prepareEnv"].as_bool().unwrap_or(false);
            let settings = hub.settings.read().unwrap().clone();
            tokio::task::spawn_blocking(move || {
                let root = crate::gitops::worktree_root(&settings);
                if auto_name {
                    let style = crate::gitops::effective_worktree_codename_style(&settings);
                    let folder = crate::gitops::pick_worktree_codename(
                        &root,
                        &cwd,
                        &uuid::Uuid::new_v4().to_string(),
                        style,
                    );
                    let effective_branch = if let Some(explicit) = branch {
                        Some(explicit)
                    } else if existing_branch {
                        None
                    } else {
                        let desired = branch_slug
                            .as_deref()
                            .and_then(crate::gitops::parse_generated_branch_name)
                            .unwrap_or_else(|| crate::gitops::format_temporary_worktree_branch(&folder));
                        let dir_input = crate::paths::expand(&cwd);
                        let resolved = crate::gitops::main_repo_root(&dir_input)
                            .or_else(|| crate::gitops::repo_root(&dir_input))
                            .and_then(|r| crate::gitops::resolve_available_branch_name(&r, &desired).ok())
                            .unwrap_or(desired);
                        Some(resolved)
                    };
                    crate::gitops::worktree_add_with(
                        &root,
                        &cwd,
                        &folder,
                        effective_branch.as_deref(),
                        base.as_deref(),
                        existing_branch,
                        prepare_env,
                    )
                } else {
                    crate::gitops::worktree_add_with(
                        &root,
                        &cwd,
                        name.as_deref().unwrap_or(""),
                        branch.as_deref(),
                        base.as_deref(),
                        existing_branch,
                        prepare_env,
                    )
                }
            })
            .await??
        }
        GIT_WORKTREE_REMOVE => {
            let path = s(&p, "path")?.to_string();
            let cwd = p["cwd"].as_str().map(str::to_string);
            let force = p["force"].as_bool().unwrap_or(false);
            let delete_branch = p["deleteBranch"].as_bool().unwrap_or(false);
            let approve_archive = p["approveArchiveSha256"].as_str().map(str::to_string);
            let root = crate::gitops::worktree_root(&hub.settings.read().unwrap());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                // Validate eligibility and cleanliness BEFORE running archive hooks or tearing down
                // shared workspace terminals so a rejected removal never kills live user processes.
                let resolved = crate::gitops::preflight_worktree_remove(
                    &root,
                    cwd.as_deref(),
                    &path,
                    force,
                )?;
                let archive_repo = cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&resolved);
                crate::worktree_config::run_trusted_archive_hook_if_any(
                    archive_repo,
                    &resolved,
                    approve_archive.as_deref(),
                );
                hub2.delete_workspace_terminals(&resolved);
                if let Some(repo_cwd) = cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    crate::gitops::worktree_remove_in_repo(repo_cwd, &resolved, force, delete_branch)
                } else {
                    crate::gitops::worktree_remove(&root, &resolved, force, delete_branch)
                }
            })
            .await??;
            crate::statusline::invalidate_all();
            Value::Null
        }
        SESSION_ENTER_WORKTREE => {
            let sid = s(&p, "sessionId")?.to_string();
            let name = p["name"].as_str().map(str::to_string);
            let branch = p["branch"].as_str().map(str::to_string);
            let base = p["base"].as_str().map(str::to_string);
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || {
                hub2.enter_worktree(&sid, name.as_deref(), branch.as_deref(), base.as_deref())
            })
            .await??;
            serde_json::to_value(info)?
        }
        SESSION_RENAME_WORKTREE => {
            let sid = s(&p, "sessionId")?.to_string();
            let branch = s(&p, "branch")?.to_string();
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.rename_worktree_branch(&sid, &branch)).await??;
            serde_json::to_value(info)?
        }
        SESSION_SET_CLIENT_MCP => {
            let sid = s(&p, "sessionId")?.to_string();
            let list: Vec<ClientMcp> = serde_json::from_value(p["clientMcp"].clone()).map_err(|e| {
                AppError::coded(error_codes::INVALID_PARAMS, "clientMcp.invalid", format!("Invalid clientMcp: {e}"))
                    .param("cause", e.to_string())
            })?;
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.set_client_mcp(&sid, list)).await??;
            serde_json::to_value(info)?
        }
        SESSION_SET_SYSTEM_PROMPT => {
            let sid = s(&p, "sessionId")?.to_string();
            let prompt = p["prompt"].as_str().map(str::to_string);
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.set_system_prompt(&sid, prompt)).await??;
            serde_json::to_value(info)?
        }
        SESSION_SET_BOT => {
            let sid = s(&p, "sessionId")?.to_string();
            let bot: Option<BotLink> = serde_json::from_value(p["bot"].clone()).map_err(|e| {
                AppError::coded(error_codes::INVALID_PARAMS, "bots.invalidLink", format!("Invalid bot link: {e}"))
                    .param("cause", e.to_string())
            })?;
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.set_bot(&sid, bot)).await??;
            serde_json::to_value(info)?
        }
        BOT_MCP => {
            return Err(AppError::forbidden("server.mcpProxyLocalOnly", "MCP proxy accepts local connections only").into());
        }
        // Handled in serve_conn, which knows the connection
        CLIENT_HELLO | CLIENT_MCP_RESULT | CLIENT_MCP_PROXY | CLIENTS_LIST | CLIENT_CALL | CLIENT_RESULT | CLIENT_EVENT => {
            return Err(AppError::forbidden("server.clientConnOnly", "Can only be called on a client connection").into());
        }
        GIT_DISCARD => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Vec<String> = serde_json::from_value(p["paths"].clone())?;
            tokio::task::spawn_blocking(move || crate::gitops::discard(&cwd, &paths)).await??;
            Value::Null
        }
        GIT_COMMIT => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Vec<String> = serde_json::from_value(p["paths"].clone())?;
            let msg = s(&p, "message")?.to_string();
            tokio::task::spawn_blocking(move || crate::gitops::commit(&cwd, &paths, &msg)).await??
        }
        GIT_LOG => {
            let cwd = s(&p, "cwd")?.to_string();
            let skip = p["skip"].as_u64().unwrap_or(0) as usize;
            let limit = p["limit"].as_u64().unwrap_or(50).clamp(1, 500) as usize;
            let query = p["query"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || crate::gitops::log_with(&cwd, skip, limit, query.as_deref())).await??
        }
        GIT_SHOW => {
            let cwd = s(&p, "cwd")?.to_string();
            let hash = s(&p, "hash")?.to_string();
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::show(&cwd, &hash, only.as_deref())).await??
        }
        GIT_BLOB => {
            let cwd = s(&p, "cwd")?.to_string();
            let path = s(&p, "path")?.to_string();
            let rev = s(&p, "rev")?.to_string();
            tokio::task::spawn_blocking(move || crate::gitops::blob(&cwd, &path, &rev)).await??
        }
        GIT_WORKTREES => {
            let cwd = s(&p, "cwd")?.to_string();
            let details = p["details"].as_bool().unwrap_or(false);
            let start_gen = hub.worktree_sync_gen();
            let val = tokio::task::spawn_blocking(move || crate::gitops::worktrees_with(&cwd, details)).await??;
            let pairs = collect_worktree_branch_pairs(&val);
            hub.sync_worktree_branches_async(pairs, start_gen);
            val
        }
        GIT_BRANCHES => {
            let cwd = s(&p, "cwd")?.to_string();
            let include_remote = p["includeRemote"].as_bool().unwrap_or(true);
            tokio::task::spawn_blocking(move || crate::gitops::branches_with(&cwd, include_remote)).await??
        }
        GIT_CHECKOUT => {
            let cwd = s(&p, "cwd")?.to_string();
            let cwd_sync = cwd.clone();
            let branch = s(&p, "branch")?.to_string();
            let create = p["create"].as_bool().unwrap_or(false);
            let base = p["base"].as_str().map(str::to_string);
            hub.bump_worktree_sync_gen();
            let val = tokio::task::spawn_blocking(move || crate::gitops::checkout(&cwd, &branch, create, base.as_deref())).await??;
            hub.bump_worktree_sync_gen();
            crate::statusline::invalidate_all();
            if let Some(live) = val["branch"].as_str() {
                hub.sync_worktree_branch_for_cwd(&cwd_sync, live);
            }
            val
        }
        GIT_RENAME_BRANCH => {
            let cwd = s(&p, "cwd")?.to_string();
            let cwd_sync = cwd.clone();
            let old_branch = p["oldBranch"].as_str().map(str::to_string);
            let old_given = old_branch.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
            let new_branch = s(&p, "newBranch")?.to_string();
            hub.bump_worktree_sync_gen();
            let (val, worktrees_opt) = tokio::task::spawn_blocking(move || {
                let val = crate::gitops::rename_branch(&cwd, old_branch.as_deref(), &new_branch, false)?;
                let wts = if old_given {
                    crate::gitops::worktrees_with(&cwd, false).ok()
                } else {
                    None
                };
                Ok::<_, anyhow::Error>((val, wts))
            })
            .await??;
            hub.bump_worktree_sync_gen();
            crate::statusline::invalidate_all();
            if let Some(wts) = worktrees_opt {
                let pairs = collect_worktree_branch_pairs(&wts);
                hub.sync_worktree_branches_batch(&pairs);
            } else if let Some(live) = val["branch"].as_str() {
                hub.sync_worktree_branch_for_cwd(&cwd_sync, live);
            }
            val
        }
        GIT_PUSH => {
            let cwd = s(&p, "cwd")?.to_string();
            let remote = p["remote"].as_str().map(str::to_string);
            let branch = p["branch"].as_str().map(str::to_string);
            let set_upstream = p["setUpstream"].as_bool().unwrap_or(true);
            let force_with_lease = p["forceWithLease"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                crate::gitops::push_with(&cwd, remote.as_deref(), branch.as_deref(), set_upstream, force_with_lease)
            })
            .await??
        }
        GIT_FETCH => {
            let cwd = s(&p, "cwd")?.to_string();
            let remote = p["remote"].as_str().map(str::to_string);
            let prune = p["prune"].as_bool().unwrap_or(true);
            tokio::task::spawn_blocking(move || crate::gitops::fetch(&cwd, remote.as_deref(), prune)).await??
        }
        GIT_PULL => {
            let cwd = s(&p, "cwd")?.to_string();
            let rebase = p["rebase"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || crate::gitops::pull(&cwd, rebase)).await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_MERGE_PREVIEW => {
            let cwd = s(&p, "cwd")?.to_string();
            let source = s(&p, "source")?.to_string();
            let target = p["target"].as_str().map(str::to_string);
            let mode = p["mode"].as_str().unwrap_or("merge").to_string();
            tokio::task::spawn_blocking(move || {
                crate::gitops::merge_preview(&cwd, &source, target.as_deref(), &mode)
            })
            .await??
        }
        GIT_MERGE => {
            let cwd = s(&p, "cwd")?.to_string();
            let source = s(&p, "source")?.to_string();
            let target = p["target"].as_str().map(str::to_string);
            let squash = p["squash"].as_bool().unwrap_or(false);
            let message = p["message"].as_str().map(str::to_string);
            let keep_conflicts = p["keepConflicts"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || {
                crate::gitops::merge_with(&cwd, &source, target.as_deref(), squash, message.as_deref(), keep_conflicts)
            })
            .await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_REBASE => {
            let cwd = s(&p, "cwd")?.to_string();
            let onto = s(&p, "onto")?.to_string();
            let keep_conflicts = p["keepConflicts"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || {
                crate::gitops::rebase_with(&cwd, &onto, keep_conflicts)
            })
            .await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_CONFLICT_STATUS => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::gitops::conflict_status(&cwd)).await??
        }
        GIT_CONFLICT_ABORT => {
            let cwd = s(&p, "cwd")?.to_string();
            let val = tokio::task::spawn_blocking(move || crate::gitops::conflict_abort(&cwd)).await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_GENERATE_COMMIT_MSG => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Option<Vec<String>> = p["paths"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::generate_commit_msg(&cwd, paths.as_deref())).await??
        }
        GIT_WORKTREE_CONFIG => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::worktree_config::inspect_worktree_config(&cwd)).await??
        }
        GIT_WORKTREE_RUN_HOOK => {
            let cwd = s(&p, "cwd")?.to_string();
            let wt_path = p["worktreePath"].as_str().map(str::to_string).unwrap_or_else(|| cwd.clone());
            let hook = s(&p, "hook")?.to_string();
            let approve_sha256 = p["approveSha256"].as_str().map(str::to_string);
            let trust_only = p["trustOnly"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                crate::worktree_config::run_worktree_hook_with(
                    &cwd,
                    &wt_path,
                    &hook,
                    approve_sha256.as_deref(),
                    trust_only,
                )
            })
            .await??
        }
        GIT_WORKTREE_DISK_USAGE => {
            let root = crate::gitops::worktree_root(&hub.settings.read().unwrap());
            let sessions = hub.list();
            tokio::task::spawn_blocking(move || {
                crate::worktree_config::worktree_disk_usage(&root, &sessions)
            })
            .await??
        }
        GIT_FORGE_STATUS => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::forge::forge_status(&cwd)).await??
        }
        GIT_PR_TEMPLATE => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::forge::pr_template(&cwd)).await??
        }
        GIT_PR_CREATE => {
            let cwd = s(&p, "cwd")?.to_string();
            let title = s(&p, "title")?.to_string();
            let body = p["body"].as_str().unwrap_or("").to_string();
            let base = p["base"].as_str().map(str::to_string);
            let draft = p["draft"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                crate::forge::pr_create(&cwd, &title, &body, base.as_deref(), draft)
            })
            .await??
        }
        GIT_PR_CHECKS => {
            let cwd = s(&p, "cwd")?.to_string();
            let number = p["number"].as_u64();
            tokio::task::spawn_blocking(move || crate::forge::pr_checks(&cwd, number)).await??
        }
        GIT_PR_CHECK_LOG => {
            let cwd = s(&p, "cwd")?.to_string();
            let run_id = p["runId"].as_str().map(str::to_string);
            let job_id = p["jobId"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::forge::pr_check_log(&cwd, run_id.as_deref(), job_id.as_deref())
            })
            .await??
        }
        GIT_PR_COMMENTS => {
            let cwd = s(&p, "cwd")?.to_string();
            let number = p["number"].as_u64();
            tokio::task::spawn_blocking(move || crate::forge::pr_comments(&cwd, number)).await??
        }
        GIT_BRANCH_DELETE => {
            let cwd = s(&p, "cwd")?.to_string();
            let branch = s(&p, "branch")?.to_string();
            let force = p["force"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || crate::gitops::branch_delete(&cwd, &branch, force)).await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_WORKTREE_PRUNE => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Option<Vec<String>> = p["paths"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            let delete_branches = p["deleteBranches"].as_bool().unwrap_or(false);
            let hub2 = hub.clone();
            let val = tokio::task::spawn_blocking(move || {
                let cwd_cb = cwd.clone();
                crate::gitops::worktree_prune_excluding_with_hook(
                    &cwd,
                    paths.as_deref(),
                    delete_branches,
                    &std::collections::HashSet::new(),
                    |wt_path| {
                        crate::worktree_config::run_trusted_archive_hook_if_any(&cwd_cb, wt_path, None);
                        hub2.delete_workspace_terminals(wt_path);
                    },
                )
            })
            .await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_BRANCH_DIFF => {
            let cwd = s(&p, "cwd")?.to_string();
            let base = p["base"].as_str().map(str::to_string);
            let with_diff = p["diff"].as_bool().unwrap_or(true);
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::branch_diff(&cwd, base.as_deref(), with_diff, only.as_deref())).await??
        }
        GIT_REF_DIFF => {
            let cwd = s(&p, "cwd")?.to_string();
            let base_ref = s(&p, "baseRef")?.to_string();
            let end_ref = s(&p, "endRef")?.to_string();
            let with_diff = p["diff"].as_bool().unwrap_or(true);
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::ref_diff(&cwd, &base_ref, &end_ref, with_diff, only.as_deref())).await??
        }
        GIT_REVIEW_SCOPE => {
            let cwd = s(&p, "cwd")?.to_string();
            let params = p.clone();
            tokio::task::spawn_blocking(move || crate::gitops::review_scope(&cwd, &params)).await??
        }
        FS_SEARCH => {
            let root = s(&p, "root")?.to_string();
            let q = p["query"].as_str().unwrap_or("").to_string();
            let limit = p["limit"].as_u64().unwrap_or(30).min(200) as usize;
            tokio::task::spawn_blocking(move || crate::fsapi::search(&root, &q, limit)).await??
        }
        NAV_DEFINITION => {
            let req = crate::code_nav::DefRequest {
                root: s(&p, "root")?.to_string(),
                path: p["path"].as_str().unwrap_or("").to_string(),
                line: p["line"].as_u64().unwrap_or(1).max(1) as usize,
                col: p["col"].as_u64().unwrap_or(0) as usize,
                symbol: p["symbol"].as_str().map(str::to_string),
                kind: p["kind"].as_str().map(str::to_string),
                path_text: p["pathText"].as_str().map(str::to_string),
                container: p["container"].as_str().map(str::to_string),
                content: p["content"].as_str().map(str::to_string),
                limit: p["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize,
            };
            tokio::task::spawn_blocking(move || crate::code_nav::definition(req)).await??
        }
        NAV_REFERENCES => {
            let req = crate::code_nav::RefRequest {
                root: s(&p, "root")?.to_string(),
                path: p["path"].as_str().unwrap_or("").to_string(),
                line: p["line"].as_u64().unwrap_or(1).max(1) as usize,
                col: p["col"].as_u64().unwrap_or(0) as usize,
                symbol: s(&p, "symbol")?.to_string(),
                content: p["content"].as_str().map(str::to_string),
                include_declaration: p["includeDeclaration"].as_bool().unwrap_or(false),
                context_lines: p["contextLines"].as_u64().unwrap_or(3).min(8) as usize,
                limit: p["limit"].as_u64().unwrap_or(200).clamp(1, 500) as usize,
            };
            tokio::task::spawn_blocking(move || crate::code_nav::references(req)).await??
        }
        SESSION_IMAGE => {
            let (sid, iid) = (s(&p, "sessionId")?.to_string(), s(&p, "imageId")?.to_string());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.image(&sid, &iid)).await??
        }
        SESSION_ATTACH_FILE => {
            let sid = s(&p, "sessionId")?.to_string();
            let (name, data) = (s(&p, "name")?.to_string(), s(&p, "data")?.to_string());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                hub2.info(&sid)?;
                crate::hub::attach_file(&sid, &name, &data)
            })
            .await??
        }
        SESSION_ATTACH_APPEND => {
            let sid = s(&p, "sessionId")?.to_string();
            let (path, data) = (s(&p, "path")?.to_string(), s(&p, "data")?.to_string());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                hub2.info(&sid)?;
                crate::hub::attach_append(&sid, &path, &data)
            })
            .await??
        }
        SESSION_LOG_FILE => {
            let sid = s(&p, "sessionId")?.to_string();
            // Terminal mode: make sure the recorded tool session is still the one this process is on
            hub.guess_terminal_session(&sid).await;
            let info = hub.info(&sid)?;
            let terminal = info.mode == SessionMode::Terminal;
            // Whether there is anything to hand off, so the client doesn't have to fetch events to find out.
            // Messages typed into a terminal aren't in our event log, so terminal mode asks the tool's own log
            let logged = if terminal { 0 } else { hub.store.count_user_messages(&info.id)? };
            let (path, has_user) = match info.external_id.clone() {
                Some(ext) => {
                    let hub2 = hub.clone();
                    let info2 = info.clone();
                    tokio::task::spawn_blocking(move || {
                        let settings = hub2.settings.read().unwrap().clone();
                        let agent = hub2.agents.resolve_session(&info2, &settings);
                        let hist = agent.as_ref().and_then(|a| a.history());
                        let path = hist.and_then(|h| h.session_file(&ext, None));
                        let has = if terminal {
                            match hist {
                                Some(h) => h.has_user_messages(&ext, path.as_deref()),
                                None => logged > 0,
                            }
                        } else {
                            logged > 0
                        };
                        (path, has)
                    })
                    .await?
                }
                None => (None, logged > 0),
            };
            json!({ "path": path.map(|p| p.display().to_string()), "hasUser": has_user })
        }
        SESSION_REVOKE_READ => {
            crate::session_mcp::revoke(&hub, s(&p, "sessionId")?, s(&p, "targetId")?)?;
            Value::Null
        }
        SESSION_READ_GRANTS => crate::session_mcp::list_grants(&hub, s(&p, "sessionId")?)?,
        SESSION_DIGEST => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.guess_terminal_session(&sid).await;
            let h = hub.clone();
            let text = tokio::task::spawn_blocking(move || crate::session_mcp::reference_digest(&h, &sid)).await??;
            json!({ "text": text })
        }
        SESSION_MODELS => {
            let sid = s(&p, "sessionId")?.to_string();
            if p["refresh"].as_bool() == Some(true) {
                hub.refresh_session_models(&sid).await?
            } else {
                let hub2 = hub.clone();
                tokio::task::spawn_blocking(move || hub2.session_models(&sid)).await??
            }
        }
        SESSION_SET_MODEL => {
            let sid = s(&p, "sessionId")?.to_string();
            let model = p["model"].as_str().unwrap_or("").to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_model(&sid, &model)).await??;
            Value::Null
        }
        PROXY_SET_HOSTS => {
            let hosts: Vec<yi_client::hosts::HostConfig> = serde_json::from_value(p["hosts"].clone())?;
            let known_hosts = p["knownHosts"].as_str().unwrap_or("").to_string();
            tokio::task::spawn_blocking(move || crate::proxy::set_hosts(hosts, &known_hosts)).await??;
            Value::Null
        }
        PROXY_LIST => tokio::task::spawn_blocking(crate::proxy::list).await?,
        SESSION_CLEAR => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.clear(&sid).await?;
            if let Ok(bots) = hub.bots() {
                bots.reset_session_sync(&sid);
            }
            Value::Null
        }
        SESSION_REWIND => {
            let sid = s(&p, "sessionId")?.to_string();
            let target_user_seq = p["targetUserSeq"]
                .as_i64()
                .or_else(|| p["targetSeq"].as_i64())
                .ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: targetUserSeq")
                        .param("param", "targetUserSeq")
                })?;
            let restore_files = p["restoreFiles"].as_bool().unwrap_or(false);
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.rewind(&sid, target_user_seq, restore_files)).await??
        }
        SESSION_REWIND_UNDO => {
            let sid = s(&p, "sessionId")?.to_string();
            let undo_ref = s(&p, "undoRef")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.rewind_undo(&sid, &undo_ref)).await??
        }
        SESSION_COMPACT => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            let sid2 = sid.clone();
            tokio::task::spawn_blocking(move || hub2.compact(&sid2)).await??;
            if let Ok(bots) = hub.bots() {
                bots.reset_session_sync(&sid);
            }
            Value::Null
        }
        SESSION_STOP_TASK => {
            let sid = s(&p, "sessionId")?.to_string();
            let tid = s(&p, "taskId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.stop_task(&sid, &tid)).await??;
            Value::Null
        }
        SESSION_TASK_EVENTS => {
            let sid = s(&p, "sessionId")?.to_string();
            let tid = s(&p, "taskId")?.to_string();
            let limit = p["limit"].as_u64().map(|n| n as usize);
            let hub2 = hub.clone();
            let resp = tokio::task::spawn_blocking(move || hub2.task_events(&sid, &tid, limit)).await??;
            serde_json::to_value(resp)?
        }
        SESSION_SET_MODEL_CONFIG => {
            let sid = s(&p, "sessionId")?.to_string();
            let cid = s(&p, "configId")?.to_string();
            let val = s(&p, "value")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_model_config(&sid, &cid, &val)).await??;
            Value::Null
        }
        SESSION_SET_EFFORT => {
            let sid = s(&p, "sessionId")?.to_string();
            let effort = p["effort"].as_str().unwrap_or("").to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_effort(&sid, &effort)).await??;
            Value::Null
        }
        AGENTS_MODELS | TOOLS_MODELS => {
            let refresh = p["refresh"].as_bool() == Some(true);
            let agent_id = match parse_agent_param(&p) {
                Ok(id) => id,
                Err(e) => {
                    if !refresh
                        && p["tool"].as_str().map(str::trim) == Some("acp")
                        && p["acpAgentId"].as_str().map(str::trim).is_none_or(str::is_empty)
                    {
                        return Ok(json!([]));
                    }
                    return Err(e);
                }
            };
            let account = hub.agent_model_scope(
                &agent_id,
                p["accountId"].as_str().filter(|s| !s.is_empty()),
            );
            let cached = hub.saved_or_fallback_for(&agent_id, account.as_deref());
            if refresh {
                let models = hub.refresh_agent_models(&agent_id, account).await?;
                let added = models.iter().filter(|m| !cached.iter().any(|c| c.id == m.id)).count();
                json!({ "models": models, "added": added, "changed": models != cached })
            } else if hub.needs_models_probe_for(&agent_id, account.as_deref()) {
                if let Some(models) = hub
                    .probe_agent_models_once(&agent_id, account.clone(), !cached.is_empty())
                    .await
                {
                    serde_json::to_value(models)?
                } else {
                    let settings = hub.settings.read().unwrap().clone();
                    let models = match hub.agents.resolve(&agent_id, &settings) {
                        Some(agent) => match agent.probe() {
                            Some(probe) => probe
                                .probe_models(hub, &settings, account.as_deref())
                                .await
                                .map(|r| r.models)
                                .unwrap_or_default(),
                            None => vec![],
                        },
                        None => vec![],
                    };
                    hub.remember_agent_models(&agent_id, account.as_deref(), &models);
                    serde_json::to_value(if models.is_empty() {
                        cached
                    } else {
                        hub.saved_or_fallback_for(&agent_id, account.as_deref())
                    })?
                }
            } else {
                serde_json::to_value(cached)?
            }
        }
        AGENTS_MODEL_CONFIG | TOOLS_MODEL_CONFIG => {
            let model = s(&p, "model")?;
            if model.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing parameter: model",
                )
                .param("param", "model")
                .into());
            }
            let agent_id = if raw_agent_or_tool(&p).is_some() {
                parse_agent_param(&p)?
            } else {
                // Legacy v1 `tools.modelConfig` callers omit `tool` because only Cursor supported it.
                AgentId::builtin(ToolKind::Cursor.as_str())
            };
            let account_id = p["accountId"].as_str().filter(|s| !s.is_empty());
            serde_json::to_value(
                hub.model_config_for(&agent_id, model, p["cwd"].as_str().unwrap_or(""), account_id)
                    .await?,
            )?
        }
        AGENTS_LATEST | TOOLS_LATEST => {
            let hub2 = hub.clone();
            let refresh = p["refresh"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::toolupdate::latest(&hub2, refresh)).await?
        }
        AGENTS_UPDATE | TOOLS_UPDATE => {
            let agent_id = parse_agent_param(&p)?;
            crate::toolupdate::start_agent(hub, agent_id).await?
        }
        AGENTS_QUOTA | TOOLS_QUOTA => {
            if let Some(raw) = raw_agent_or_tool(&p) {
                match raw {
                    "shell" => {
                        return Err(AppError::unsupported(
                            "quota.shellUnsupported",
                            "Terminal sessions do not have models or quota",
                        )
                        .into())
                    }
                    "files" => {
                        return Err(AppError::unsupported(
                            "quota.filesUnsupported",
                            "Files sessions do not have models or quota",
                        )
                        .into())
                    }
                    "browser" => {
                        return Err(AppError::unsupported(
                            "quota.browserUnsupported",
                            "Browser sessions do not have models or quota",
                        )
                        .into())
                    }
                    _ => {}
                }
            }
            let agent_id = parse_agent_param(&p)?;
            let account_id = p["accountId"].as_str().filter(|s| !s.is_empty());
            let settings = hub.settings.read().unwrap().clone();
            let refresh = p["refresh"].as_bool().unwrap_or(false);
            let agent = hub.agents.resolve(&agent_id, &settings).ok_or_else(|| {
                AppError::unsupported(
                    "quota.toolUnsupported",
                    format!("{} does not have a unified account quota", agent_id.as_str()),
                )
            })?;
            crate::probe::quota_for_agent(hub, agent, &settings, account_id, refresh).await?
        }
        AGENTS_QUOTAS | TOOLS_QUOTAS => {
            let agent_filter = parse_optional_agent_param(&p)?;
            let refresh = p["refresh"].as_bool().unwrap_or(false);
            let refresh_inactive = p["refreshInactive"].as_bool().unwrap_or(false);
            crate::probe::quotas_for_registry(hub, agent_filter.as_ref(), refresh, refresh_inactive)
                .await?
        }
        AGENTS_ACCOUNTS_LIST | TOOLS_ACCOUNTS_LIST => {
            let agent_filter = parse_optional_agent_param(&p)?;
            let check_native = p["checkNative"].as_bool().unwrap_or(true);
            let hub2 = hub.clone();
            let filter_clone = agent_filter.clone();
            let list = tokio::task::spawn_blocking(move || {
                let in_use = hub2.account_in_use_counts();
                let base_dir = hub2.accounts.base_dir().to_path_buf();
                hub2.accounts.list(
                    filter_clone.as_ref(),
                    &in_use,
                    &|agent, aid| crate::probe::cached_quota(agent, aid, &base_dir),
                    check_native,
                )
            })
            .await?;
            let active_logins: Vec<_> = hub
                .logins
                .active_jobs(agent_filter.as_ref())
                .into_iter()
                .filter(|j| {
                    j.agent
                        .as_ref()
                        .is_some_and(|a| hub.accounts.supports_accounts(a))
                })
                .collect();
            json!({ "agents": list, "tools": list, "logins": active_logins })
        }
        AGENTS_ACCOUNTS_CAPTURE | TOOLS_ACCOUNTS_CAPTURE => {
            let agent_id = parse_agent_param(&p)?;
            let label = p["label"].as_str().map(str::to_string);
            let source = p["source"].as_str().map(str::to_string);
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let mut v = hub2.accounts.capture_with_source(
                    &agent_id,
                    label.as_deref(),
                    source.as_deref(),
                )?;
                if let Some(driver) = hub2.accounts.driver(&agent_id) {
                    driver.post_capture(&hub2.accounts, &mut v, label.as_deref());
                }
                hub2.publish_accounts_updated(&agent_id, v.active.then(|| v.id.clone()));
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_SAVE | TOOLS_ACCOUNTS_SAVE => {
            let agent_id = parse_agent_param(&p)?;
            let auth_kind = p
                .get("authKind")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<AccountAuthKind>(v.clone()))
                .transpose()?;
            let api_config = p
                .get("apiConfig")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<ApiKeyConfig>(v.clone()))
                .transpose()?;
            let req = crate::accounts::SaveAccountRequest {
                agent: agent_id.clone(),
                id: p["id"].as_str().map(str::to_string),
                label: p["label"].as_str().map(str::to_string),
                auth_kind,
                allow_auto_failover: p["allowAutoFailover"].as_bool(),
                priority: p["priority"].as_i64().map(|n| n as i32),
                api_config,
                verified_identity: None,
                activate: p["activate"].as_bool().unwrap_or(false),
            };
            let clear_cache = req.api_config.is_some();
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let mut req = req;
                let verified_payload = if let Some(driver) = hub2.accounts.driver(&agent_id) {
                    driver.verify_before_save(&mut req)?
                } else {
                    None
                };
                let v = hub2.accounts.save(req)?;
                if clear_cache {
                    crate::probe::clear_account_cache(&agent_id, &v.id);
                }
                if let Some(driver) = hub2.accounts.driver(&agent_id) {
                    driver.post_save(&hub2.accounts, &v, verified_payload);
                }
                hub2.on_account_updated(&agent_id, &v);
                hub2.publish_accounts_updated(&agent_id, v.active.then(|| v.id.clone()));
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_CONVERT | TOOLS_ACCOUNTS_CONVERT => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let to = serde_json::from_value::<AccountAuthKind>(p["to"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "account.invalidConvertTarget", "Parameter 'to' must be apiKey or oauth")
            })?;
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let v = match hub2.accounts.driver(&agent_id) {
                    Some(driver) => driver.convert_auth(&hub2.accounts, &account_id, to)?,
                    None => {
                        return Err(AppError::unsupported(
                            "account.convertCodexOnly",
                            "Only Codex accounts can be converted",
                        )
                        .into())
                    }
                };
                crate::probe::clear_account_cache(&agent_id, &v.id);
                hub2.on_account_updated(&agent_id, &v);
                hub2.publish_accounts_updated(&agent_id, v.active.then(|| v.id.clone()));
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_DELETE | TOOLS_ACCOUNTS_DELETE => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                hub2.accounts.delete(&agent_id, &account_id)?;
                crate::probe::clear_account_cache(&agent_id, &account_id);
                hub2.on_account_deleted(&agent_id, &account_id);
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            Value::Null
        }
        AGENTS_ACCOUNTS_ACTIVATE | TOOLS_ACCOUNTS_ACTIVATE => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let out = hub2.accounts.activate(&agent_id, &account_id)?;
                if out.host_switched {
                    hub2.on_host_account_activated(&agent_id, &account_id, Some("host_active"));
                } else {
                    hub2.publish_accounts_updated(&agent_id, Some(account_id));
                }
                Ok::<_, anyhow::Error>(out)
            })
            .await??;
            json!({ "account": outcome.account, "hostSwitched": outcome.host_switched })
        }
        AGENTS_ACCOUNTS_REORDER | TOOLS_ACCOUNTS_REORDER => {
            let agent_id = parse_agent_param(&p)?;
            let ids: Vec<String> = serde_json::from_value(p["ids"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: ids").param("param", "ids")
            })?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                hub2.accounts.reorder(&agent_id, &ids)?;
                hub2.publish_accounts_updated(&agent_id, None);
                Ok(())
            })
            .await??;
            Value::Null
        }
        AGENTS_ACCOUNTS_TEST | TOOLS_ACCOUNTS_TEST => {
            let agent_id = parse_agent_param(&p)?;
            let mut cfg: ApiKeyConfig = serde_json::from_value(p["apiConfig"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: apiConfig").param("param", "apiConfig")
            })?;
            let saved = p["accountId"]
                .as_str()
                .and_then(|id| hub.accounts.get_stored(&agent_id, id))
                .and_then(|a| a.api_config);
            resolve_account_test_config(&mut cfg, saved.as_ref())?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                let settings = hub2.settings.read().unwrap().clone();
                let res = hub2
                    .agents
                    .resolve(&agent_id, &settings)
                    .and_then(|a| a.probe().and_then(|p| p.test_api_key(&cfg)))
                    .unwrap_or_else(|| {
                        Err(AppError::unsupported(
                            "account.testConnectionUnsupported",
                            format!("Connection testing is not supported for {}", agent_id.as_str()),
                        )
                        .param("tool", agent_id.as_str())
                        .param("agent", agent_id.as_str())
                        .into())
                    });
                match res {
                    Ok(models) => json!({ "ok": true, "models": models }),
                    Err(e) => {
                        let detail = e.chain().find_map(|c| c.downcast_ref::<AppError>()).and_then(|a| a.detail.clone());
                        let mut v = json!({ "ok": false, "error": e.to_string() });
                        if let Some(d) = detail {
                            v["errorDetail"] = json!(d);
                        }
                        v
                    }
                }
            })
            .await?
        }
        AGENTS_ACCOUNTS_SET_POLICY | TOOLS_ACCOUNTS_SET_POLICY => {
            let agent_id = parse_agent_param(&p)?;
            let auto_failover = p["autoFailover"].as_bool().ok_or_else(|| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: autoFailover")
                    .param("param", "autoFailover")
            })?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                hub2.accounts.set_policy(&agent_id, auto_failover)?;
                hub2.publish_accounts_updated(&agent_id, None);
                Ok(())
            })
            .await??;
            Value::Null
        }
        AGENTS_ACCOUNTS_LOGIN_START | TOOLS_ACCOUNTS_LOGIN_START => {
            let agent_id = parse_agent_param(&p)?;
            let req = crate::account_login::StartLoginRequest {
                agent: agent_id,
                mode: p["mode"].as_str().map(str::to_string),
                account_id: p["accountId"].as_str().map(str::to_string),
                label: p["label"].as_str().map(str::to_string),
            };
            let settings = hub.settings.read().unwrap().clone();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let changed_hub = hub.clone();
            let on_changed: crate::account_login::AccountsChangedFn = Arc::new(move |a, aid, host_switched| {
                if host_switched {
                    if let Some(id) = aid {
                        changed_hub.on_host_account_activated(a, &id, Some("host_active"));
                        return;
                    }
                }
                changed_hub.publish_accounts_updated(a, aid);
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.start(req, &settings, emit, on_changed)).await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_LOGIN_INPUT | TOOLS_ACCOUNTS_LOGIN_INPUT => {
            let job_id = s(&p, "jobId")?.to_string();
            let input = p["input"].as_str().unwrap_or("").to_string();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.send_input(&job_id, &input, emit)).await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_LOGIN_CANCEL | TOOLS_ACCOUNTS_LOGIN_CANCEL => {
            let job_id = s(&p, "jobId")?.to_string();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.cancel(&job_id, emit)).await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_EXPORT | TOOLS_ACCOUNTS_EXPORT => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.accounts.export_bundle(&agent_id, &account_id)).await??
        }
        AGENTS_ACCOUNTS_REVEAL | TOOLS_ACCOUNTS_REVEAL => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            let cfg = tokio::task::spawn_blocking(move || hub2.accounts.reveal_api_config(&agent_id, &account_id)).await??;
            serde_json::to_value(cfg)?
        }
        AGENTS_ACCOUNTS_IMPORT | TOOLS_ACCOUNTS_IMPORT => {
            let bundle = if p.get("bundle").is_some() { p["bundle"].clone() } else { p.clone() };
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let v = hub2.accounts.import_bundle(bundle)?;
                if let Some(a) = v.agent.as_ref() {
                    hub2.publish_accounts_updated(a, v.active.then(|| v.id.clone()));
                }
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_LIST | TOOLS_ACCOUNTS_PROVIDERS_LIST => {
            let agent_id = parse_agent_param(&p)?;
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let logins = hub.logins.active_jobs(Some(&agent_id));
            let summary = tokio::task::spawn_blocking(move || {
                agent.provider_auth().unwrap().list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_SAVE_KEY | TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let api_key = s(&p, "apiKey")?.to_string();
            let label = p["label"].as_str().map(str::to_string);
            let active = p["active"].as_bool().unwrap_or(true);
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let summary = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                pa.save_key(&settings, &provider_id, &api_key, label.as_deref(), active)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                pa.list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_SWITCH | TOOLS_ACCOUNTS_PROVIDERS_SWITCH => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let credential_id = s(&p, "credentialId")?.to_string();
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let summary = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                pa.switch_credential(&settings, &provider_id, &credential_id)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                pa.list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_REMOVE | TOOLS_ACCOUNTS_PROVIDERS_REMOVE => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let credential_id = s(&p, "credentialId")?.to_string();
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let summary = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                pa.remove_credential(&settings, &provider_id, &credential_id)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                pa.list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_EXPORT | TOOLS_ACCOUNTS_PROVIDERS_EXPORT => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = p["providerId"].as_str().map(str::to_string);
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let bundle = tokio::task::spawn_blocking(move || {
                agent.provider_auth().unwrap().export_credentials(&settings, provider_id.as_deref())
            })
            .await??;
            json!({ "bundle": bundle })
        }
        AGENTS_ACCOUNTS_PROVIDERS_IMPORT | TOOLS_ACCOUNTS_PROVIDERS_IMPORT => {
            let agent_id = parse_agent_param(&p)?;
            let bundle = s(&p, "bundle")?.to_string();
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let (imported, summary) = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                let n = pa.import_credentials(&settings, &bundle)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                let s = pa.list(logins)?;
                Ok::<_, anyhow::Error>((n, s))
            })
            .await??;
            json!({ "imported": imported, "summary": summary })
        }
        AGENTS_ACCOUNTS_PROVIDERS_LOGIN_START | TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let method = s(&p, "method")?.to_string();
            let answers: std::collections::BTreeMap<String, String> = match p.get("answers") {
                Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.invalidProviderParam",
                        "Invalid answers",
                    )
                    .param("field", "answers")
                })?,
                _ => std::collections::BTreeMap::new(),
            };
            let settings = hub.settings.read().unwrap().clone();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let changed_hub = hub.clone();
            let on_changed: crate::account_login::AccountsChangedFn = Arc::new(move |a, aid, _| {
                changed_hub.publish_accounts_updated(a, aid);
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || {
                hub2.logins.start_provider_login(
                    &agent_id,
                    &provider_id,
                    &method,
                    answers,
                    &settings,
                    emit,
                    on_changed,
                )
            })
            .await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL | TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL => {
            let job_id = s(&p, "jobId")?.to_string();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.cancel(&job_id, emit)).await??;
            serde_json::to_value(upd)?
        }
        SESSION_SWITCH_ACCOUNT => {
            let sid = s(&p, "sessionId")?.to_string();
            let account_id = s(&p, "accountId")?.to_string();
            let auto_continue = p["autoContinue"].as_bool().unwrap_or(false);
            let info = hub.switch_session_account_async(&sid, &account_id, auto_continue).await?;
            serde_json::to_value(info)?
        }
        SESSION_RESUME => {
            let sid = s(&p, "sessionId")?.to_string();
            let cols = p["cols"].as_u64().unwrap_or(120) as u16;
            let rows = p["rows"].as_u64().unwrap_or(32) as u16;
            hub.guess_terminal_session(&sid).await;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.resume(&sid, cols, rows)).await??;
            Value::Null
        }
        SESSION_INTERRUPT => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.interrupt(&sid)).await??;
            Value::Null
        }
        SESSION_PERMISSION => {
            let sid = s(&p, "sessionId")?;
            let req_id = s(&p, "requestId")?;
            let opt_id = s(&p, "optionId")?;
            if !hub.desktop.try_resolve_confirm(hub, sid, req_id, opt_id) {
                hub.command(
                    sid,
                    AdapterCmd::Permission {
                        request_id: req_id.to_string(),
                        option_id: opt_id.to_string(),
                        answers: serde_json::from_value(p["answers"].clone()).unwrap_or_default(),
                    },
                )?;
            }
            Value::Null
        }
        SESSION_KILL => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.kill(&sid)).await??;
            Value::Null
        }
        SESSION_DELETE => {
            let sid = s(&p, "sessionId")?.to_string();
            let delete_profile = p["deleteProfile"].as_bool().unwrap_or(false);
            hub.prepare_session_delete(&sid, delete_profile).await;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.delete_with_opts(&sid, delete_profile)).await??;
            Value::Null
        }
        SESSION_BATCH_DELETE => {
            let raw_ids = p
                .get("sessionIds")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: sessionIds",
                    )
                    .param("param", "sessionIds")
                })?;
            let delete_profile = p["deleteProfile"].as_bool().unwrap_or(false);
            let mut seen = std::collections::HashSet::with_capacity(raw_ids.len());
            let mut ordered_ids: Vec<String> = Vec::with_capacity(raw_ids.len());
            for item in raw_ids {
                if let Some(sid) = item.as_str().map(str::trim).filter(|id| !id.is_empty()) {
                    if seen.insert(sid.to_string()) {
                        ordered_ids.push(sid.to_string());
                    }
                }
            }
            let mut deleted: Vec<String> = Vec::new();
            let mut missing: Vec<String> = Vec::new();
            let mut failed: Vec<Value> = Vec::new();
            // Execute strictly sequentially in caller order so sessions sharing a worktree never race
            // archive hooks or `worktree_remove`, and the caller's active-last ordering is preserved.
            for sid in ordered_ids {
                hub.prepare_session_delete(&sid, delete_profile).await;
                let hub2 = hub.clone();
                let sid_clone = sid.clone();
                let res = tokio::task::spawn_blocking(move || {
                    hub2.delete_with_opts(&sid_clone, delete_profile)
                })
                .await?;
                match res {
                    Ok(()) => deleted.push(sid),
                    Err(e) => {
                        let app = e.chain().find_map(|c| c.downcast_ref::<AppError>());
                        if app.is_some_and(|a| a.code == error_codes::NOT_FOUND) {
                            missing.push(sid);
                        } else {
                            let mut entry = json!({
                                "sessionId": sid,
                                "error": e.to_string(),
                            });
                            if let Some(d) = app.and_then(|a| a.detail.clone()) {
                                entry["errorDetail"] = json!(d);
                            }
                            failed.push(entry);
                        }
                    }
                }
            }
            json!({
                "deleted": deleted,
                "missing": missing,
                "failed": failed,
            })
        }
        SESSION_RENAME => {
            let sid = s(&p, "sessionId")?.to_string();
            let title = s(&p, "title")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.rename(&sid, &title)).await??;
            Value::Null
        }
        PTY_INPUT => {
            let data = base64::engine::general_purpose::STANDARD.decode(s(&p, "data")?)?;
            hub.command(s(&p, "sessionId")?, AdapterCmd::PtyInput(data))?;
            Value::Null
        }
        PTY_SCROLL => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.info(&sid)?;
            let (lines, cancel) = (p["lines"].as_i64().unwrap_or(0), p["cancel"].as_bool().unwrap_or(false));
            let name = crate::tmux::session_name(&sid);
            match tokio::task::spawn_blocking(move || crate::tmux::scroll(&name, lines, cancel)).await? {
                Some((position, history)) => json!({ "inTmux": true, "position": position, "history": history }),
                None => json!({ "inTmux": false }),
            }
        }
        PTY_RESIZE => {
            hub.command(
                s(&p, "sessionId")?,
                AdapterCmd::PtyResize {
                    cols: p["cols"].as_u64().unwrap_or(80) as u16,
                    rows: p["rows"].as_u64().unwrap_or(24) as u16,
                },
            )?;
            Value::Null
        }
        HISTORY_LIST => {
            let envelope = p["envelope"].as_bool().unwrap_or(false);
            let settings = hub.settings.read().unwrap().clone();
            let agent = match parse_history_list_filter(&p)? {
                HistoryAgentFilter::All => None,
                HistoryAgentFilter::Agent(aid) if hub.agents.resolve(&aid, &settings).is_some() => {
                    Some(aid)
                }
                HistoryAgentFilter::Agent(_) | HistoryAgentFilter::Empty => {
                    return Ok(if envelope {
                        serde_json::to_value(HistoryListResponse {
                            entries: Vec::new(),
                            noise_count: 0,
                            from_cache: true,
                            syncing: false,
                            truncated: false,
                            elapsed_ms: 0,
                        })?
                    } else {
                        Value::Array(Vec::new())
                    });
                }
            };
            let opts = crate::history::HistoryListOpts {
                agent,
                cwd: p["cwd"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty()),
                since_ms: p["sinceMs"].as_i64().filter(|&v| v > 0),
                limit: p["limit"].as_u64().map(|n| n as usize),
                include_noise: p["includeNoise"].as_bool().unwrap_or(false),
                refresh: p["refresh"].as_bool().unwrap_or(false),
                cached_first: p["cachedFirst"].as_bool().unwrap_or(envelope),
                local_only: p["localOnly"].as_bool().unwrap_or(false),
            };
            let imported = hub.imported_external_ids();
            let resp = crate::history::list_query_with_registry(
                opts,
                Some(&hub.store),
                &hub.agents,
                &settings,
                Some(&hub.accounts),
                &imported,
            )
            .await;
            if envelope {
                serde_json::to_value(resp)?
            } else {
                serde_json::to_value(resp.entries)?
            }
        }
        HISTORY_READ => {
            let agent_id = parse_agent_param(&p)?;
            let id = s(&p, "id")?.to_string();
            let limit = p["limit"].as_u64().map(|n| (n as usize).clamp(1, 5000));
            let envelope = p["envelope"].as_bool().unwrap_or(false);
            let hub2 = hub.clone();
            let (evs, truncated, file_size) = tokio::task::spawn_blocking(move || {
                let settings = hub2.settings.read().unwrap().clone();
                let resolved = hub2.agents.resolve(&agent_id, &settings);
                if let Some(hist) = resolved.as_ref().and_then(|a| a.history()) {
                    return hist.read_limited(&id, limit);
                }
                Err(AppError::unsupported(
                    "history.resumeRequiredToView",
                    "Resume this session to view history for this tool",
                )
                .into())
            })
            .await??;
            let events: Vec<Event> = evs
                .into_iter()
                .enumerate()
                .map(|(i, body)| Event {
                    seq: i as i64 + 1,
                    ts: 0,
                    body,
                })
                .collect();
            if envelope {
                serde_json::to_value(HistoryReadResponse {
                    events,
                    truncated,
                    file_size,
                })?
            } else {
                serde_json::to_value(events)?
            }
        }
        HISTORY_IMPORT => {
            let launch = p["launch"].as_bool().unwrap_or(false);
            let items: Vec<HistoryImportItem> = if let Some(arr) = p.get("items") {
                serde_json::from_value(arr.clone())?
            } else {
                vec![serde_json::from_value(p.clone())?]
            };
            serde_json::to_value(hub.import_history(items, launch).await)?
        }
        FS_LIST => {
            let path = p["path"].as_str().unwrap_or("~").to_string();
            let show_hidden = p["showHidden"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::list(&path, show_hidden)).await??
        }
        FS_READ if p["image"].as_bool() == Some(true) => {
            let path = s(&p, "path")?.to_string();
            let (strict, probe) = (p["strict"].as_bool() == Some(true), p["probe"].as_bool() == Some(true));
            let if_unchanged = p["ifModified"].as_i64().zip(p["ifSize"].as_u64());
            tokio::task::spawn_blocking(move || crate::fsapi::read_image_if_changed(&path, strict, probe, if_unchanged)).await??
        }
        FS_READ if p["media"].is_string() => {
            let path = s(&p, "path")?.to_string();
            let media = p["media"].as_str().unwrap_or("").to_string();
            let strict = p["strict"].as_bool() == Some(true);
            let probe = p["probe"].as_bool() == Some(true);
            let offset = p["offset"].as_u64();
            let length = p["length"].as_u64();
            tokio::task::spawn_blocking(move || crate::fsapi::read_media(&path, &media, strict, probe, offset, length)).await??
        }
        FS_READ if p["raw"].as_bool() == Some(true) => {
            let path = s(&p, "path")?.to_string();
            let root = p["root"].as_str().map(str::to_string);
            if p["offset"].is_u64() || p["length"].is_u64() {
                let offset = p["offset"].as_u64().unwrap_or(0);
                let length = p["length"].as_u64().unwrap_or(1024 * 1024);
                tokio::task::spawn_blocking(move || crate::fsapi::read_raw_range(&path, root.as_deref(), offset, length)).await??
            } else {
                let if_unchanged = p["ifModified"].as_i64().zip(p["ifSize"].as_u64());
                tokio::task::spawn_blocking(move || crate::fsapi::read_raw_if_changed(&path, root.as_deref(), if_unchanged)).await??
            }
        }
        PORTS_LIST => tokio::task::spawn_blocking(crate::ports::list).await??,
        FS_GREP => {
            let root = s(&p, "root")?.to_string();
            let q = p["query"].as_str().unwrap_or("").to_string();
            let o = grep_opts(&p);
            let limit = p["limit"].as_u64().unwrap_or(500).min(20000) as usize;
            tokio::task::spawn_blocking(move || crate::fsapi::grep(&root, &q, &o, limit)).await??
        }
        FS_REPLACE => {
            let root = s(&p, "root")?.to_string();
            let q = p["query"].as_str().unwrap_or("").to_string();
            let o = grep_opts(&p);
            let dry = p["dryRun"].as_bool().unwrap_or(false);
            let files: Vec<crate::fsapi::ReplaceFile> = p["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|f| crate::fsapi::ReplaceFile {
                            path: f["path"].as_str().unwrap_or("").to_string(),
                            stat: f["stat"].as_array().and_then(|v| Some((v.first()?.as_i64()?, v.get(1)?.as_u64()?))),
                            only: f["matches"].as_array().map(|m| {
                                m.iter()
                                    .filter_map(|x| Some((x.get(0)?.as_u64()? as usize, x.get(1)?.as_u64()? as usize)))
                                    .collect()
                            }),
                            content: f["content"].as_str().map(str::to_string),
                        })
                        .collect()
                })
                .unwrap_or_default();
            tokio::task::spawn_blocking(move || crate::fsapi::replace(&root, &q, &o, &files, dry)).await??
        }
        FS_UPLOAD => {
            let path = s(&p, "path")?.to_string();
            let data = s(&p, "data")?.to_string();
            let ow = p["overwrite"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::upload(&path, &data, ow)).await??
        }
        FS_READ => {
            let path = s(&p, "path")?.to_string();
            let tail = p["tail"].as_bool().unwrap_or(false);
            let if_unchanged = p["ifModified"].as_i64().zip(p["ifSize"].as_u64());
            tokio::task::spawn_blocking(move || crate::fsapi::read_if_changed(&path, tail, if_unchanged)).await??
        }
        FS_READ_NOTEBOOK => {
            let path = s(&p, "path")?.to_string();
            let max_inline = p["maxInlineOutputBytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok());
            tokio::task::spawn_blocking(move || crate::fsapi::read_notebook(&path, max_inline)).await??
        }
        FS_READ_NOTEBOOK_OUTPUT => {
            let path = s(&p, "path")?.to_string();
            let ref_id = s(&p, "refId")?.to_string();
            let expected_etag = p["expectedEtag"].as_str().map(str::to_string);
            let expected_sha256 = p["sha256"]
                .as_str()
                .or_else(|| p["expectedSha256"].as_str())
                .map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::fsapi::read_notebook_output(
                    &path,
                    &ref_id,
                    expected_etag.as_deref(),
                    expected_sha256.as_deref(),
                )
            })
            .await??
        }
        FS_WRITE_NOTEBOOK => {
            let path = s(&p, "path")?.to_string();
            let content = s(&p, "content")?.to_string();
            let expected_etag = p["expectedEtag"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::fsapi::write_notebook(&path, &content, expected_etag.as_deref())
            })
            .await??
        }
        FS_WRITE => {
            let path = s(&p, "path")?.to_string();
            let content = s(&p, "content")?.to_string();
            let expect_modified = p["expectModified"].as_i64();
            let expect_size = p["expectSize"].as_u64();
            let create_only = p["createOnly"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::write(&path, &content, expect_modified, expect_size, create_only)).await??
        }
        FS_MKDIR => {
            let path = s(&p, "path")?.to_string();
            tokio::task::spawn_blocking(move || crate::fsapi::mkdir(&path)).await??
        }
        FS_RENAME => {
            let from = s(&p, "from")?.to_string();
            let to = s(&p, "to")?.to_string();
            tokio::task::spawn_blocking(move || crate::fsapi::rename(&from, &to)).await??
        }
        FS_DELETE => {
            let path = s(&p, "path")?.to_string();
            let recursive = p["recursive"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::delete(&path, recursive)).await??
        }
        FS_ROOTS => tokio::task::spawn_blocking(crate::fsapi::roots).await?,
        STATS_USAGE => {
            // The first time requires scanning Claude / Codex logs, so do it on a blocking thread
            let h = hub.clone();
            let q = crate::stats::UsageQuery {
                days: p["days"].as_i64(),
                from: p["from"].as_str().map(str::to_string),
                to: p["to"].as_str().map(str::to_string),
                all: p["all"].as_bool().unwrap_or(false),
                cwd: p["cwd"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
                tz_offset_min: p["tzOffset"].as_i64().unwrap_or(0),
            };
            tokio::task::spawn_blocking(move || crate::stats::usage_with_registry(&h.store, &h.agents, &q)).await??
        }
        SETTINGS_GET => serde_json::to_value(crate::mcp::redact(hub.settings.read().unwrap().clone()))?,
        SETTINGS_SET => {
            let hub2 = hub.clone();
            let p2 = p.clone();
            let (old, new) = tokio::task::spawn_blocking(move || hub2.update_settings(p2)).await??;
            hub.mcp_settings_changed(&old, &new);
            hub.browsers.settings_changed(&old, &new);
            if old.memory != new.memory {
                hub.memory_changed();
            }
            hub.agents.invalidate_detect_cache();
            if old.acp_agents != new.acp_agents {
                for prev in &old.acp_agents {
                    let changed = match new.acp_agents.iter().find(|n| n.id == prev.id) {
                        None => true,
                        Some(cur) => cur.command != prev.command || cur.args != prev.args,
                    };
                    if changed {
                        hub.invalidate_tool_commands(&format!("acp:{}", prev.id));
                    }
                }
            }
            if old.acp_agents != new.acp_agents || old.agents != new.agents || old.tools != new.tools {
                let hub3 = hub.clone();
                if let Ok(agent_list) = tokio::task::spawn_blocking(move || agents(&hub3, true)).await {
                    hub.agents_changed(agent_list);
                }
            }
            serde_json::to_value(crate::mcp::redact(new))?
        }
        "relay.pairing" => tokio::task::spawn_blocking(crate::relay::pairing_info).await??,
        "relay.configure" => {
            let url = p["url"].as_str().unwrap_or("").to_string();
            let fp = p["fp"].as_str().map(str::to_string);
            let invite = p["invite"].as_str().map(str::to_string);
            let enabled = p["enabled"].as_bool().unwrap_or(true);
            let link = p["link"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::relay::configure(&url, fp.as_deref(), invite.as_deref(), enabled, link.as_deref())
            })
            .await??
        }
        "relay.pairStart" => tokio::task::spawn_blocking(crate::relay::pair_start).await??,
        "relay.clients" => tokio::task::spawn_blocking(crate::relay::clients).await??,
        "relay.revoke" => {
            let id = s(&p, "id")?.to_string();
            tokio::task::spawn_blocking(move || crate::relay::revoke(&id)).await??
        }
        "relay.renameClient" => {
            let id = s(&p, "id")?.to_string();
            let name = s(&p, "name")?.to_string();
            tokio::task::spawn_blocking(move || crate::relay::rename_client(&id, &name)).await??
        }
        "relay.reset" => tokio::task::spawn_blocking(crate::relay::reset).await??,
        "relay.invite" => crate::relay::invite().await?,
        DAEMON_SHUTDOWN => {
            hub.shutdown.notify_waiters();
            Value::Null
        }
        m if methods::is_bot_rpc(m) => Box::pin(hub.bots()?.command(m, p)).await?,
        _ => return Err(AppError::method_not_found(method).into()),
    })
}

/// Search options shared by fs.grep and fs.replace
fn grep_opts(p: &Value) -> crate::fsapi::GrepOpts {
    let overrides = p["overrides"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let text = v.as_str()?;
                    if k.is_empty()
                        || k.contains('\0')
                        || k.split(['/', '\\']).any(|c| c == "..")
                        || std::path::Path::new(k).is_absolute()
                        || text.len() > 2 * 1024 * 1024
                    {
                        return None;
                    }
                    Some((k.clone(), text.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    crate::fsapi::GrepOpts {
        case_sensitive: p["caseSensitive"].as_bool().unwrap_or(false),
        whole_word: p["wholeWord"].as_bool().unwrap_or(false),
        regex: p["regex"].as_bool().unwrap_or(false),
        include: p["include"].as_str().unwrap_or("").to_string(),
        exclude: p["exclude"].as_str().unwrap_or("").to_string(),
        paths: p["paths"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()),
        replace: p["replace"].as_str().map(str::to_string),
        preserve_case: p["preserveCase"].as_bool().unwrap_or(false),
        overrides,
    }
}

fn collect_worktree_branch_pairs(val: &Value) -> Vec<(String, String)> {
    val["worktrees"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item["detached"].as_bool() != Some(true))
                .filter_map(|item| {
                    let wt_path = item["path"].as_str()?;
                    let wt_branch = item["branch"].as_str()?;
                    Some((wt_path.to_string(), wt_branch.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_read_granting_requests_are_classified() {
        assert!(grants_session_read(methods::SESSION_DIGEST, &json!({"sessionId": "a"})));
        assert!(grants_session_read(methods::SESSION_LIST, &json!({})));
        assert!(grants_session_read(methods::SESSION_HISTORY, &json!({"sessionId": "a"})));
        assert!(grants_session_read(methods::SESSION_SUBSCRIBE, &json!({"sessionId": "a"})));
        assert!(grants_session_read(methods::SESSION_SEND, &json!({"sessionId": "a", "readSessions": ["b"]})));
        assert!(!grants_session_read(methods::SESSION_SEND, &json!({"sessionId": "a", "readSessions": []})));
        assert!(!grants_session_read(methods::SESSION_SEND, &json!({"sessionId": "a", "text": "hi"})));
        assert!(grants_session_read(methods::SESSION_CREATE, &json!({"handoffFrom": "a"})));
        assert!(grants_session_read(methods::SEARCH_MESSAGES, &json!({"query": "x"})));
        assert!(grants_session_read(methods::SEARCH_SESSIONS, &json!({"query": "x"})));
        assert!(!grants_session_read(methods::SESSION_CREATE, &json!({"tool": "codex"})));
        assert!(!grants_session_read(methods::SESSION_READ_GRANTS, &json!({"sessionId": "a"})));
        // Bounded and deduplicated
        let many: Vec<String> = (0..40).map(|i| format!("s{}", i % 20)).collect();
        assert_eq!(read_sessions(&json!({"readSessions": many})).len(), 16);
        assert_eq!(read_sessions(&json!({"readSessions": ["x", "x", " ", "y"]})), ["x", "y"]);
    }

    #[tokio::test]
    async fn desktop_proxy_rejects_remote_peers_and_forwarded_local_connections() {
        for (method, error, peer, marker) in [
            (methods::COMPUTER_USE_MCP, "Desktop proxy accepts local connections only", "ssh", ""),
            (methods::COMPUTER_USE_MCP, "Desktop proxy accepts local connections only", "relay", ""),
            (methods::COMPUTER_USE_MCP, "Desktop proxy accepts local connections only", "local", yi_proto::BRIDGE_REMOTE_MARK),
            (methods::BROWSER_USE_MCP, "Browser proxy accepts local connections only", "ssh", ""),
            (methods::BROWSER_USE_MCP, "Browser proxy accepts local connections only", "relay", ""),
            (methods::BROWSER_USE_MCP, "Browser proxy accepts local connections only", "local", yi_proto::BRIDGE_REMOTE_MARK),
            (methods::MEMORY_MCP, "Memory proxy accepts local connections only", "ssh", ""),
            (methods::MEMORY_MCP, "Memory proxy accepts local connections only", "relay", ""),
            (methods::MEMORY_MCP, "Memory proxy accepts local connections only", "local", yi_proto::BRIDGE_REMOTE_MARK),
        ] {
            let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
            let (mut client, server) = tokio::io::duplex(4096);
            let (r, w) = tokio::io::split(server);
            let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, peer)));
            let request = json!({"id":1,"method":method,"params":{}});
            let packet = format!("{}{}{}\n", marker, if marker.is_empty() { "" } else { "\n" }, request);
            client.write_all(packet.as_bytes()).await.unwrap();
            let mut reader = BufReader::new(client);
            let mut response = String::new();
            tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut response)).await.unwrap().unwrap();
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["id"], 1);
            assert_eq!(response["error"]["message"], error);
            drop(reader);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn accounts_reveal_returns_unredacted_api_config() {
        let dir = tempfile::tempdir().unwrap();
        let accounts = Arc::new(crate::accounts::test_manager(
            dir.path().join("yi"),
            dir.path().join("home"),
        ));
        let hub = Hub::with_accounts(
            crate::store::Store::open_memory().unwrap(),
            DaemonSettings::default(),
            accounts,
        );
        let view = hub
            .accounts
            .save(crate::accounts::SaveAccountRequest {
                label: Some("Reveal Test".into()),
                auth_kind: Some(AccountAuthKind::ApiKey),
                api_config: Some(ApiKeyConfig {
                    api_key: "sk-ant-plain-123".into(),
                    auth_token: "tok-plain-456".into(),
                    extra_env: [("CUSTOM_SECRET".into(), "sec-789".into())].into_iter().collect(),
                    ..Default::default()
                }),
                ..crate::accounts::SaveAccountRequest::for_agent(AgentId::builtin("claude"))
            })
            .unwrap();
        assert_eq!(view.api_config.as_ref().unwrap().api_key, "********");

        let (mut client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
        let request = json!({
            "id": 1,
            "method": methods::TOOLS_ACCOUNTS_REVEAL,
            "params": { "tool": "claude", "accountId": view.id }
        });
        client.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let mut response = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut response))
            .await
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["apiKey"], "sk-ant-plain-123");
        assert_eq!(response["result"]["authToken"], "tok-plain-456");
        assert_eq!(response["result"]["extraEnv"]["CUSTOM_SECRET"], "sec-789");
        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn nav_rpc_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.ts"), "export function greetUser(name: string) { return name; }\n").unwrap();
        std::fs::write(dir.path().join("app.ts"), "import { greetUser } from './lib';\ngreetUser('hi');\n").unwrap();
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (mut client, server) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));

        let def_req = json!({
            "id": 1,
            "method": methods::NAV_DEFINITION,
            "params": {
                "root": dir.path().display().to_string(),
                "path": "app.ts",
                "line": 2,
                "col": 2,
                "symbol": "greetUser",
                "kind": "symbol"
            }
        });
        client.write_all(format!("{def_req}\n").as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let mut line = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(3), reader.read_line(&mut line)).await.unwrap().unwrap();
        let def_resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(def_resp["id"], 1);
        assert_eq!(def_resp["result"]["locations"][0]["path"], "lib.ts");
        assert_eq!(def_resp["result"]["locations"][0]["line"], 1);

        let mut client = reader.into_inner();
        let ref_req = json!({
            "id": 2,
            "method": methods::NAV_REFERENCES,
            "params": {
                "root": dir.path().display().to_string(),
                "path": "lib.ts",
                "line": 1,
                "col": 16,
                "symbol": "greetUser",
                "includeDeclaration": false
            }
        });
        client.write_all(format!("{ref_req}\n").as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        line.clear();
        tokio::time::timeout(std::time::Duration::from_secs(3), reader.read_line(&mut line)).await.unwrap().unwrap();
        let ref_resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ref_resp["id"], 2);
        assert_eq!(ref_resp["result"]["totalHits"], 2);

        // Unsaved draft content forwarded via NAV_REFERENCES
        let mut client = reader.into_inner();
        let draft_ref_req = json!({
            "id": 3,
            "method": methods::NAV_REFERENCES,
            "params": {
                "root": dir.path().display().to_string(),
                "path": "lib.ts",
                "line": 1,
                "col": 16,
                "symbol": "greetUser",
                "content": "export function greetUser(name: string) { return name; }\ngreetUser('unsaved');\n",
                "includeDeclaration": false
            }
        });
        client.write_all(format!("{draft_ref_req}\n").as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        line.clear();
        tokio::time::timeout(std::time::Duration::from_secs(3), reader.read_line(&mut line)).await.unwrap().unwrap();
        let draft_resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(draft_resp["id"], 3);
        assert_eq!(draft_resp["result"]["totalHits"], 3);
        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn fs_write_requires_string_content() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("keep.txt");
        std::fs::write(&file, "keep me").unwrap();

        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
        let mut reader = BufReader::new(client);

        for (id, params) in [
            (1, json!({ "path": file.display().to_string() })),
            (2, json!({ "path": file.display().to_string(), "content": Value::Null })),
            (3, json!({ "path": file.display().to_string(), "content": 123 })),
        ] {
            let req = json!({ "id": id, "method": methods::FS_WRITE, "params": params });
            reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
            let mut line = String::new();
            tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["id"], id);
            assert!(resp["result"].is_null());
            assert!(resp["error"]["message"].as_str().unwrap_or("").contains("content"));
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");
        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn slow_client_ev_backpressure_emits_resync_without_blocking_rpc() {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (client, server) = tokio::io::duplex(256);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));
        let mut reader = BufReader::new(client);

        // Complete one warmup RPC so serve_conn has subscribed to hub.bus and spawned forward/writer.
        let warmup = json!({ "id": 1, "method": methods::SESSION_LIST, "params": {} });
        reader.get_mut().write_all(format!("{warmup}\n").as_bytes()).await.unwrap();
        let mut warmup_line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut warmup_line))
            .await
            .unwrap()
            .unwrap();
        let warmup_resp: Value = serde_json::from_str(&warmup_line).unwrap();
        assert_eq!(warmup_resp["id"], 1);

        // Flood hub.bus past EV_CHAN_CAP without draining the duplex pipe so the event queue overflows.
        for i in 0..(EV_CHAN_CAP + 80) {
            let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
                session_id: None,
                method: methods::EV_SESSION_UPDATED,
                params: json!({ "id": format!("s-{i}"), "pad": "x".repeat(256) }),
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let req = json!({ "id": 99, "method": methods::SESSION_LIST, "params": {} });
        reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();

        let mut saw_resync = false;
        let mut saw_resp = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(saw_resync && saw_resp) && tokio::time::Instant::now() < deadline {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
            assert!(n > 0);
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["method"] == "resync" {
                saw_resync = true;
            } else if v["id"] == 99 {
                saw_resp = true;
                assert!(v["result"].is_array());
            }
        }
        assert!(saw_resync, "expected resync notification when ev queue overflowed");
        assert!(saw_resp, "expected RPC response despite event backpressure");

        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn browser_view_lifecycle_preserves_fifo_order() {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
        let mut reader = BufReader::new(client);

        let batch = format!(
            "{}\n{}\n",
            json!({ "id": 1, "method": methods::BROWSER_VIEW_ATTACH, "params": { "sessionId": "missing" } }),
            json!({ "id": 2, "method": methods::BROWSER_VIEW_DETACH, "params": { "sessionId": "missing" } })
        );
        reader.get_mut().write_all(batch.as_bytes()).await.unwrap();

        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            ids.push(v["id"].as_i64().unwrap());
        }
        assert_eq!(ids, vec![1, 2]);
        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn returns_structured_rpc_error_codes_over_wire() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("conflict.txt");
        std::fs::write(&file, "v1").unwrap();

        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
        let mut reader = BufReader::new(client);

        let missing = dir.path().join("missing.txt");
        for (id, method, params, expected_code) in [
            (1, "no.such.method", json!({}), error_codes::METHOD_NOT_FOUND),
            (
                2,
                methods::FS_WRITE,
                json!({ "path": file.display().to_string(), "content": "v2", "createOnly": true }),
                error_codes::ALREADY_EXISTS,
            ),
            (
                3,
                methods::FS_WRITE,
                json!({ "path": file.display().to_string(), "content": "v2", "expectModified": 1, "expectSize": 999 }),
                error_codes::CONFLICT,
            ),
            (
                4,
                methods::FS_GREP,
                json!({ "root": missing.display().to_string(), "query": "abc" }),
                error_codes::NOT_FOUND,
            ),
            (
                5,
                methods::FS_READ,
                json!({ "path": missing.display().to_string() }),
                error_codes::NOT_FOUND,
            ),
        ] {
            let req = json!({ "id": id, "method": method, "params": params });
            reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["id"], id);
            assert_eq!(resp["error"]["code"].as_i64(), Some(expected_code as i64), "resp={resp}");
        }
        drop(reader);
        task.await.unwrap();
    }

    #[test]
    fn browser_admin_rpcs_are_blocked_from_tool_subprocesses() {
        for m in [
            methods::BROWSER_PROFILES_LIST,
            methods::BROWSER_PROFILES_DELETE,
            methods::BROWSER_SESSION_COOKIES,
            methods::BROWSER_SESSION_CLEAR_DATA,
            methods::BROWSER_SESSION_DOWNLOADS,
            methods::BROWSER_SESSION_DEVTOOLS,
            methods::BROWSER_BOOKMARKS_LIST,
            methods::SESSION_BROWSER_USE,
            methods::BROWSER_VIEW_ATTACH,
            methods::BROWSER_VIEW_INPUT,
        ] {
            assert!(is_browser_admin_method(m), "expected {m} to be restricted");
        }
        assert!(!is_browser_admin_method(methods::BROWSER_USE_MCP));
        assert!(!is_browser_admin_method(methods::SESSION_LIST));
    }

    #[test]
    fn bot_session_control_rpcs_are_blocked_from_tool_subprocesses() {
        let store = crate::store::Store::open_memory().unwrap();
        let make_sess = |id: &str, ext_id: Option<&str>, bot: Value| -> yi_proto::SessionInfo {
            serde_json::from_value(json!({
                "id": id,
                "tool": "claude",
                "mode": "structured",
                "cwd": "/tmp",
                "title": id,
                "status": "idle",
                "externalId": ext_id,
                "createdAt": 1,
                "updatedAt": 1,
                "lastSeq": 0,
                "pendingPermissions": 0,
                "usage": {},
                "bot": bot
            }))
            .unwrap()
        };
        store
            .save_session(&make_sess(
                "bot_sess_1",
                Some("ext_bot_1"),
                json!({ "botId": "b1", "botName": "Bot", "role": "bot" }),
            ))
            .unwrap();
        store
            .save_session(&make_sess("norm_sess_1", Some("ext_norm_1"), Value::Null))
            .unwrap();
        let hub = Hub::new(store, DaemonSettings::default());

        assert!(is_bot_session_control_rpc(&hub, methods::BOTS_LIST, &json!({})));
        assert!(is_bot_session_control_rpc(&hub, methods::SESSION_SET_BOT, &json!({ "sessionId": "norm_sess_1" })));
        assert!(is_bot_session_control_rpc(
            &hub,
            methods::SESSION_CREATE,
            &json!({ "tool": "claude", "bot": { "botId": "b1", "botName": "Bot", "role": "bot" } })
        ));
        assert!(is_bot_session_control_rpc(
            &hub,
            methods::SESSION_CREATE,
            &json!({ "tool": "claude", "parentId": "bot_sess_1", "sideChat": true })
        ));
        assert!(is_bot_session_control_rpc(
            &hub,
            methods::SESSION_CREATE,
            &json!({ "tool": "claude", "resumeId": "ext_bot_1" })
        ));
        assert!(!is_bot_session_control_rpc(
            &hub,
            methods::SESSION_CREATE,
            &json!({ "tool": "claude", "resumeId": "ext_norm_1" })
        ));
        assert!(is_bot_session_control_rpc(
            &hub,
            methods::HISTORY_IMPORT,
            &json!({ "launch": true, "items": [{ "tool": "claude", "id": "ext_bot_1", "cwd": "/tmp" }] })
        ));
        assert!(!is_bot_session_control_rpc(
            &hub,
            methods::HISTORY_IMPORT,
            &json!({ "launch": true, "items": [{ "tool": "claude", "id": "ext_norm_1", "cwd": "/tmp" }] })
        ));
        for m in [
            methods::SESSION_SEND,
            methods::SESSION_INTERRUPT,
            methods::SESSION_INTERRUPTED,
            methods::SESSION_RESUME,
            methods::SESSION_KILL,
            methods::SESSION_DELETE,
            methods::SESSION_CLEAR,
            methods::SESSION_COMPACT,
            methods::SESSION_SET_PERMISSION_MODE,
            methods::SESSION_PERMISSION,
            methods::SESSION_SET_MODE,
            methods::SESSION_QUEUE,
            methods::SESSION_COMPUTER_USE,
            methods::BROWSER_VIEW_INPUT,
            methods::PTY_INPUT,
            methods::PTY_SCROLL,
        ] {
            assert!(
                is_bot_session_control_rpc(&hub, m, &json!({ "sessionId": "bot_sess_1" })),
                "expected {m} targeting bot session to be blocked"
            );
            assert!(
                !is_bot_session_control_rpc(&hub, m, &json!({ "sessionId": "norm_sess_1" })),
                "expected {m} targeting normal session to be allowed"
            );
        }
        assert!(
            is_bot_session_control_rpc(
                &hub,
                methods::SESSION_BATCH_DELETE,
                &json!({ "sessionIds": ["norm_sess_1", "bot_sess_1"] })
            ),
            "expected session.batchDelete targeting a bot session to be blocked"
        );
        assert!(
            !is_bot_session_control_rpc(
                &hub,
                methods::SESSION_BATCH_DELETE,
                &json!({ "sessionIds": ["norm_sess_1"] })
            ),
            "expected session.batchDelete targeting normal sessions to be allowed"
        );
        assert!(!is_bot_session_control_rpc(
            &hub,
            methods::SESSION_CREATE,
            &json!({ "tool": "claude", "cwd": "/tmp" })
        ));

        // Schedule RPCs taking schedule `id` (`sch_...`) must resolve owning session_id to enforce bot guard
        let bot_sched = yi_proto::SessionSchedule {
            id: "sch_bot_guard".into(),
            session_id: "bot_sess_1".into(),
            name: "Bot Sched".into(),
            prompt: "ping".into(),
            kind: yi_proto::SessionScheduleKind::Cron,
            cron_expr: Some("0 * * * *".into()),
            overlap_policy: yi_proto::ScheduleOverlapPolicy::Skip,
            enabled: false,
            paused_reason: Some("adopted_by_bot".into()),
            max_runs: None,
            run_count: 0,
            consecutive_errors: 0,
            expires_at: None,
            next_run_at: None,
            next_run_at_iso: None,
            last_run_at: None,
            last_status: None,
            last_error: None,
            created_by: "user".into(),
            created_at: 1,
            updated_at: 1,
            host_timezone: None,
        };
        let norm_sched = yi_proto::SessionSchedule {
            id: "sch_norm_guard".into(),
            session_id: "norm_sess_1".into(),
            ..bot_sched.clone()
        };
        hub.store.save_session_schedule(&bot_sched).unwrap();
        hub.store.save_session_schedule(&norm_sched).unwrap();
        for m in [
            methods::SESSION_SCHEDULES_UPDATE,
            methods::SESSION_SCHEDULES_DELETE,
            methods::SESSION_SCHEDULES_RUN_NOW,
        ] {
            assert!(
                is_bot_session_control_rpc(&hub, m, &json!({ "id": "sch_bot_guard" })),
                "expected {m} targeting bot-owned schedule id to be blocked"
            );
            assert!(
                !is_bot_session_control_rpc(&hub, m, &json!({ "id": "sch_norm_guard" })),
                "expected {m} targeting normal session schedule id to be allowed"
            );
        }
    }

    #[tokio::test]
    async fn history_list_defaults_cached_first_off_for_legacy_array_clients() {
        assert!(!json!({})["cachedFirst"].as_bool().unwrap_or(false));
        let p_legacy = json!({});
        let env_legacy = p_legacy["envelope"].as_bool().unwrap_or(false);
        assert!(!p_legacy["cachedFirst"].as_bool().unwrap_or(env_legacy));

        let p_new = json!({ "envelope": true });
        let env_new = p_new["envelope"].as_bool().unwrap_or(false);
        assert!(p_new["cachedFirst"].as_bool().unwrap_or(env_new));

        // Verify over wire dispatch that legacy array request succeeds with an array
        // while envelope request returns an object envelope with `fromCache`/`syncing`/`elapsedMs`.
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (client, server) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, "local")));
        let mut reader = BufReader::new(client);

        for (id, params) in [
            (1, json!({ "tool": "kiro", "localOnly": true })),
            (2, json!({ "tool": "kiro", "localOnly": true, "envelope": true })),
        ] {
            let req = json!({ "id": id, "method": methods::HISTORY_LIST, "params": params });
            reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(resp["id"], id);
            if id == 1 {
                assert!(resp["result"].is_array(), "legacy response should be array: {resp}");
            } else {
                assert!(resp["result"]["entries"].is_array(), "envelope response missing entries: {resp}");
                assert!(resp["result"]["elapsedMs"].is_u64());
            }
        }
        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn ping_and_background_client_state_filtering() {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (client, server) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));
        let mut reader = BufReader::new(client);

        // Warmup + ping check
        let req_ping = json!({ "id": 1, "method": methods::PING, "params": {} });
        reader.get_mut().write_all(format!("{req_ping}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["ok"], true);

        // Enter background mode
        let req_bg = json!({ "id": 2, "method": methods::CLIENT_STATE, "params": { "background": true } });
        reader.get_mut().write_all(format!("{req_bg}\n").as_bytes()).await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], 2);
        assert_eq!(resp["result"]["background"], true);

        // Emit noisy events + notify + bots events on the bus
        for (method, params) in [
            (methods::EV_SESSION_EVENT, json!({ "sessionId": "s1" })),
            (methods::EV_SESSION_UPDATED, json!({ "id": "s1" })),
            (methods::EV_PTY_OUTPUT, json!({ "sessionId": "s1", "data": "AA==" })),
            (methods::EV_BROWSER_FRAME, json!({ "sessionId": "s1" })),
            (methods::EV_BOTS_EVENT, json!({ "type": "bots.changed" })),
            (methods::EV_NOTIFY, json!({ "sessionId": "s1", "title": "done", "body": "ok", "kind": "turn_end" })),
            (methods::EV_BOTS_EVENT, json!({ "type": "bots.notify", "title": "bot", "body": "hi" })),
            (methods::EV_BOTS_EVENT, json!({ "type": "bots.attention", "text": "check" })),
            (methods::EV_BOTS_EVENT, json!({ "type": "bots.interaction", "id": "int_1", "title": "Confirm" })),
        ] {
            let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
                session_id: None,
                method,
                params,
            }));
        }

        // Only EV_NOTIFY and bots.notify / bots.attention / bots.interaction should be forwarded
        let mut methods_seen = Vec::new();
        for _ in 0..4 {
            line.clear();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            methods_seen.push((v["method"].as_str().unwrap().to_string(), v["params"]["type"].as_str().map(str::to_string)));
        }
        assert_eq!(
            methods_seen,
            vec![
                (methods::EV_NOTIFY.into(), None),
                (methods::EV_BOTS_EVENT.into(), Some("bots.notify".into())),
                (methods::EV_BOTS_EVENT.into(), Some("bots.attention".into())),
                (methods::EV_BOTS_EVENT.into(), Some("bots.interaction".into())),
            ]
        );

        // Return to foreground mode -> EV_SESSION_UPDATED resumes normally
        let req_fg = json!({ "id": 3, "method": methods::CLIENT_STATE, "params": { "background": false } });
        reader.get_mut().write_all(format!("{req_fg}\n").as_bytes()).await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(resp["id"], 3);
        assert_eq!(resp["result"]["background"], false);

        let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
            session_id: None,
            method: methods::EV_SESSION_UPDATED,
            params: json!({ "id": "s2" }),
        }));
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["method"], methods::EV_SESSION_UPDATED);
        assert_eq!(v["params"]["id"], "s2");

        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn back_to_back_unsubscribe_and_subscribe_preserve_fifo_order() {
        let store = crate::store::Store::open_memory().unwrap();
        let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
            "id": "s-fifo",
            "tool": "claude",
            "mode": "structured",
            "cwd": "/tmp",
            "title": "s-fifo",
            "status": "idle",
            "createdAt": 1,
            "updatedAt": 1,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        }))
        .unwrap();
        store.save_session(&sess).unwrap();
        let hub = Hub::new(store, DaemonSettings::default());
        let (client, server) = tokio::io::duplex(65536);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));
        let mut reader = BufReader::new(client);

        let mut req_id = 1u64;
        // Repeatedly pipeline unsubscribe + subscribe in a single write buffer so Tokio's LIFO scheduling
        // would reliably reorder them if they were mutated inside spawned tasks.
        for round in 0..20 {
            let unsub_id = req_id;
            let sub_id = req_id + 1;
            req_id += 2;
            let batch = format!(
                "{}\n{}\n",
                json!({ "id": unsub_id, "method": methods::SESSION_UNSUBSCRIBE, "params": { "sessionId": "s-fifo" } }),
                json!({ "id": sub_id, "method": methods::SESSION_SUBSCRIBE, "params": { "sessionId": "s-fifo", "sinceSeq": 0 } }),
            );
            reader.get_mut().write_all(batch.as_bytes()).await.unwrap();
            let mut got_ids = HashSet::new();
            while got_ids.len() < 2 {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let v: Value = serde_json::from_str(&line).unwrap();
                if let Some(id) = v["id"].as_u64() {
                    assert!(v["error"].is_null(), "round {round} resp={v}");
                    got_ids.insert(id);
                }
            }
            assert!(got_ids.contains(&unsub_id) && got_ids.contains(&sub_id));

            // Subscription MUST still be active after unsubscribe->subscribe.
            let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
                session_id: Some("s-fifo".into()),
                method: methods::EV_SESSION_EVENT,
                params: json!({ "sessionId": "s-fifo", "event": { "seq": round + 1, "ts": 1, "kind": "system", "text": "ok" } }),
            }));
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let ev: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(ev["method"], methods::EV_SESSION_EVENT, "round {round} lost subscription");
            assert_eq!(ev["params"]["event"]["seq"], round + 1);
        }

        // Reverse order: subscribe followed immediately by unsubscribe in the same write buffer MUST drop the subscription.
        let sub_id = req_id;
        let unsub_id = req_id + 1;
        let batch = format!(
            "{}\n{}\n",
            json!({ "id": sub_id, "method": methods::SESSION_SUBSCRIBE, "params": { "sessionId": "s-fifo", "sinceSeq": 0 } }),
            json!({ "id": unsub_id, "method": methods::SESSION_UNSUBSCRIBE, "params": { "sessionId": "s-fifo" } }),
        );
        reader.get_mut().write_all(batch.as_bytes()).await.unwrap();
        let mut got_ids = HashSet::new();
        while got_ids.len() < 2 {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if let Some(id) = v["id"].as_u64() {
                assert!(v["error"].is_null(), "resp={v}");
                got_ids.insert(id);
            }
        }

        // Emit a session event (must be filtered out) followed by a global session.updated sentinel (must arrive).
        let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
            session_id: Some("s-fifo".into()),
            method: methods::EV_SESSION_EVENT,
            params: json!({ "sessionId": "s-fifo", "event": { "seq": 999, "ts": 1, "kind": "system", "text": "drop" } }),
        }));
        let _ = hub.bus.send(Arc::new(crate::hub::Outbound {
            session_id: None,
            method: methods::EV_SESSION_UPDATED,
            params: json!({ "id": "s-fifo", "sentinel": true }),
        }));
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["method"], methods::EV_SESSION_UPDATED, "expected unsubscribed session.event to be skipped, got {v}");
        assert_eq!(v["params"]["sentinel"], true);

        // Failed subscribe to a nonexistent session returns NOT_FOUND and cleans up `subs`.
        let bad_id = req_id + 2;
        let bad_req = json!({ "id": bad_id, "method": methods::SESSION_SUBSCRIBE, "params": { "sessionId": "missing-s", "sinceSeq": 0 } });
        reader.get_mut().write_all(format!("{bad_req}\n").as_bytes()).await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let bad_resp: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(bad_resp["id"], bad_id);
        assert!(bad_resp["error"].is_object());

        drop(reader);
        task.await.unwrap();
    }

    #[test]
    fn failed_subscribe_rollback_preserves_existing_sub_on_transient_error() {
        let mut subs = HashMap::new();

        // 1. Fresh failed subscribe removes the tentative entry.
        subs.insert("s1".to_string(), 1);
        rollback_failed_subscribe(&mut subs, "s1", 1, None, false);
        assert!(!subs.contains_key("s1"));

        // 2. Re-subscribe on an already-subscribed session restores prev_gen on transient (non-NOT_FOUND) error.
        subs.insert("s1".to_string(), 2);
        rollback_failed_subscribe(&mut subs, "s1", 2, Some(1), false);
        assert_eq!(subs.get("s1").copied(), Some(1));

        // 3. Re-subscribe that fails with NOT_FOUND removes the dead session even if previously subscribed.
        subs.insert("s1".to_string(), 3);
        rollback_failed_subscribe(&mut subs, "s1", 3, Some(1), true);
        assert!(!subs.contains_key("s1"));

        // 4. Superseded subscribe generation is left untouched.
        subs.insert("s1".to_string(), 5);
        rollback_failed_subscribe(&mut subs, "s1", 4, Some(1), true);
        assert_eq!(subs.get("s1").copied(), Some(5));

        // 5. Concurrent unsubscribe in between is never resurrected.
        subs.remove("s1");
        rollback_failed_subscribe(&mut subs, "s1", 5, Some(1), false);
        assert!(!subs.contains_key("s1"));
    }

    #[tokio::test]
    async fn session_subscribe_returns_live_snapshot_and_server_now() {
        let store = crate::store::Store::open_memory().unwrap();
        let sid = "s-live-sub".to_string();
        let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
            "id": sid,
            "tool": "claude",
            "mode": "structured",
            "cwd": "/tmp",
            "title": "s-live-sub",
            "status": "running",
            "createdAt": 1,
            "updatedAt": 1,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        }))
        .unwrap();
        store.save_session(&sess).unwrap();
        let hub = Hub::new(store, DaemonSettings::default());

        hub.emit(
            &sid,
            0,
            EventBody::UserMessage {
                text: "render mockup".into(),
                images: vec![],
                origin: None,
            },
        );
        hub.emit(&sid, 0, EventBody::thinking_delta("seg-1", "First thought. "));
        hub.emit(&sid, 0, EventBody::thinking_delta("seg-1", "Second thought."));
        hub.emit(&sid, 0, EventBody::assistant_delta("seg-2", "Partial reply"));

        // Incremental catch-up from latest persisted seq still restores in-flight streaming segments
        let last_seq = hub.info(&sid).unwrap().last_seq;
        let resp = subscribe_backlog(&hub, &json!({ "sessionId": sid, "sinceSeq": last_seq }))
            .await
            .unwrap();
        assert_eq!(resp["events"].as_array().unwrap().len(), 0);
        assert!(resp["serverNow"].as_i64().unwrap_or(0) > 0);
        assert_eq!(resp["live"]["thinking"][0]["id"], "seg-1");
        assert_eq!(resp["live"]["thinking"][0]["text"], "First thought. Second thought.");
        assert_eq!(resp["live"]["thinking"][0]["seq"], 2);
        assert_eq!(resp["live"]["thinking"][0]["afterSeq"], last_seq);
        assert!(resp["live"]["thinking"][0]["startedAt"].as_i64().unwrap_or(0) > 0);
        assert_eq!(resp["live"]["text"][0]["id"], "seg-2");
        assert_eq!(resp["live"]["text"][0]["text"], "Partial reply");
        assert_eq!(resp["live"]["text"][0]["seq"], 1);

        // Once the turn finishes, `live` is returned as an empty object `{}` (distinguishable from legacy daemons)
        hub.emit(
            &sid,
            0,
            EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let after = subscribe_backlog(&hub, &json!({ "sessionId": sid, "sinceSeq": last_seq }))
            .await
            .unwrap();
        assert!(after["live"].is_object(), "resp={after}");
        assert!(after["live"]["text"].is_null());
        assert!(after["live"]["thinking"].is_null());
    }

    #[tokio::test]
    async fn remote_peers_create_cdp_browser_sessions_and_cannot_switch_to_native() {
        async fn read_resp(reader: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Value {
            let mut line = String::new();
            loop {
                line.clear();
                tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    return v;
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let fake_chrome = dir.path().join(if cfg!(windows) { "chrome.exe" } else { "chrome" });
        std::fs::write(&fake_chrome, b"").unwrap();
        let mut settings = DaemonSettings::default();
        settings.browser.executable_path = Some(fake_chrome.to_string_lossy().into_owned());

        // Remote peers (`ssh`, `relay`, and SSH bridge over local IPC) default to CDP and reject Native
        for (peer, marker) in [
            ("ssh", ""),
            ("relay", ""),
            ("local", yi_proto::BRIDGE_REMOTE_MARK),
        ] {
            let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
            let (mut client, server) = tokio::io::duplex(8192);
            let (r, w) = tokio::io::split(server);
            let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub, r, w, peer)));

            let req1 = json!({"id": 1, "method": methods::SESSION_CREATE, "params": {"tool": "browser", "cwd": ""}});
            let packet1 = format!("{}{}{}\n", marker, if marker.is_empty() { "" } else { "\n" }, req1);
            client.write_all(packet1.as_bytes()).await.unwrap();
            let mut reader = BufReader::new(client);
            let resp1 = read_resp(&mut reader, 1).await;
            assert!(resp1["error"].is_null(), "peer={peer} resp={resp1}");
            assert_eq!(resp1["result"]["browser"]["engine"], "cdp", "peer={peer} resp={resp1}");
            let sid = resp1["result"]["id"].as_str().unwrap().to_string();

            // Explicit native on remote session.create is rejected
            let req2 = json!({"id": 2, "method": methods::SESSION_CREATE, "params": {"tool": "browser", "cwd": "", "browserEngine": "native"}});
            reader.get_mut().write_all(format!("{req2}\n").as_bytes()).await.unwrap();
            let resp2 = read_resp(&mut reader, 2).await;
            assert_eq!(resp2["error"]["data"]["key"], "browser.remoteNativeUnsupported", "peer={peer} resp={resp2}");

            // Switching to native via browser.session.update is rejected for remote peer
            let req3 = json!({"id": 3, "method": methods::BROWSER_SESSION_UPDATE, "params": {"sessionId": sid, "engine": "native"}});
            reader.get_mut().write_all(format!("{req3}\n").as_bytes()).await.unwrap();
            let resp3 = read_resp(&mut reader, 3).await;
            assert_eq!(resp3["error"]["data"]["key"], "browser.remoteNativeUnsupported", "peer={peer} resp={resp3}");

            drop(reader);
            task.await.unwrap();
        }

        // Local peer keeps dual mode: defaults to Native and can toggle CDP <-> Native
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings);
        let (mut client, server) = tokio::io::duplex(8192);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r, w, "local")));

        let req1 = json!({"id": 1, "method": methods::SESSION_CREATE, "params": {"tool": "browser", "cwd": ""}});
        client.write_all(format!("{req1}\n").as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let resp1 = read_resp(&mut reader, 1).await;
        assert_eq!(resp1["result"]["browser"]["engine"], "native");
        let sid = resp1["result"]["id"].as_str().unwrap().to_string();

        // While in Native engine, CDP-only session RPCs must be rejected without creating a stray resident CDP slot
        for (id, method, params) in [
            (10, methods::BROWSER_VIEW_ATTACH, json!({"sessionId": sid})),
            (11, methods::BROWSER_SESSION_TABS, json!({"sessionId": sid, "action": "start"})),
            (12, methods::BROWSER_SESSION_COOKIES, json!({"sessionId": sid, "action": "list"})),
            (13, methods::BROWSER_SESSION_DEVTOOLS, json!({"sessionId": sid})),
        ] {
            let req = json!({"id": id, "method": method, "params": params});
            reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
            let resp = read_resp(&mut reader, id).await;
            assert_eq!(
                resp["error"]["data"]["key"], "browser.requiresCdpMode",
                "method={method} resp={resp}"
            );
            assert!(
                !hub.browsers.enabled(&sid),
                "native browser session must not register a CDP slot on {method}"
            );
        }

        let req2 = json!({"id": 2, "method": methods::BROWSER_SESSION_UPDATE, "params": {"sessionId": sid, "engine": "cdp"}});
        reader.get_mut().write_all(format!("{req2}\n").as_bytes()).await.unwrap();
        let resp2 = read_resp(&mut reader, 2).await;
        assert_eq!(resp2["result"]["browser"]["engine"], "cdp");

        let req3 = json!({"id": 3, "method": methods::BROWSER_SESSION_UPDATE, "params": {"sessionId": sid, "engine": "native"}});
        reader.get_mut().write_all(format!("{req3}\n").as_bytes()).await.unwrap();
        let resp3 = read_resp(&mut reader, 3).await;
        assert_eq!(resp3["result"]["browser"]["engine"], "native");
        assert!(!hub.browsers.enabled(&sid), "switching back to native must release the CDP slot");

        let req4 = json!({"id": 4, "method": methods::BROWSER_VIEW_ATTACH, "params": {"sessionId": sid}});
        reader.get_mut().write_all(format!("{req4}\n").as_bytes()).await.unwrap();
        let resp4 = read_resp(&mut reader, 4).await;
        assert_eq!(resp4["error"]["data"]["key"], "browser.requiresCdpMode");
        assert!(!hub.browsers.enabled(&sid));

        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn tool_process_allowlist_blocks_accounts_proxy_port_session_and_bus() {
        async fn read_resp(reader: &mut BufReader<tokio::io::DuplexStream>, id: u64) -> Value {
            let mut line = String::new();
            loop {
                line.clear();
                tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let v: Value = serde_json::from_str(&line).unwrap();
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    return v;
                }
            }
        }

        // PEER_PID = None fails closed as `is_tool = true` on local IPC, even if the peer sends BRIDGE_REMOTE_MARK
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let (mut client, server) = tokio::io::duplex(16384);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(None, serve_conn(hub.clone(), r, w, "local")));

        let probe_methods: &[(&str, Value)] = &[
            (methods::TOOLS_ACCOUNTS_REVEAL, json!({ "tool": "claude", "id": "default" })),
            (methods::TOOLS_ACCOUNTS_EXPORT, json!({})),
            (methods::TOOLS_ACCOUNTS_PROVIDERS_LIST, json!({ "tool": "opencode" })),
            (methods::TOOLS_ACCOUNTS_PROVIDERS_LIST, json!({ "tool": "pi" })),
            (methods::TOOLS_ACCOUNTS_PROVIDERS_EXPORT, json!({ "tool": "opencode" })),
            (methods::AGENTS_ACCOUNTS_REVEAL, json!({ "agent": "claude", "id": "default" })),
            (methods::AGENTS_ACCOUNTS_EXPORT, json!({})),
            (methods::AGENTS_ACCOUNTS_PROVIDERS_LIST, json!({ "agent": "opencode" })),
            (methods::AGENTS_CUSTOM_TEST, json!({ "config": {} })),
            (methods::PROXY_CONNECT, json!({ "host": "127.0.0.1", "port": 80 })),
            (methods::PORT_CONNECT, json!({ "port": 80 })),
            (methods::SESSION_SET_PERMISSION_MODE, json!({ "sessionId": "s1", "mode": "bypass" })),
            (methods::SESSION_CREATE, json!({ "tool": "claude", "cwd": "." })),
            (methods::SESSION_LIST, json!({})),
            (methods::FS_WRITE, json!({ "path": "x.txt", "content": "hi" })),
        ];

        // Prepend BRIDGE_REMOTE_MARK to verify a tool process cannot downgrade `is_tool`
        let mut first = format!("{}\n", yi_proto::BRIDGE_REMOTE_MARK);
        first.push_str(&format!("{}\n", json!({ "id": 1, "method": methods::PING, "params": {} })));
        client.write_all(first.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(client);
        let ping_resp = read_resp(&mut reader, 1).await;
        assert!(ping_resp["error"].is_null(), "ping must stay allowed: {ping_resp}");

        // Broadcast an unrelated hub event: a tool process must NEVER receive global bus events
        hub.memory_changed();

        for (idx, (method, params)) in probe_methods.iter().enumerate() {
            let id = (idx + 2) as u64;
            let req = json!({ "id": id, "method": method, "params": params });
            reader.get_mut().write_all(format!("{req}\n").as_bytes()).await.unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let resp: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                resp.get("id").and_then(Value::as_u64),
                Some(id),
                "unexpected notification/bus leak before response to {method}: {resp}"
            );
            assert_eq!(
                resp["error"]["code"],
                json!(yi_proto::error_codes::FORBIDDEN),
                "expected -32009 FORBIDDEN for {method}, got {resp}"
            );
        }

        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn protocol_negotiation_routes_v1_and_v2_notifications_and_hello_agents() {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());

        // Connection 1: v2 client declaring `clientProtocol: 2`
        let (mut c_v2, s_v2) = tokio::io::duplex(16384);
        let (r2, w2) = tokio::io::split(s_v2);
        let t2 = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r2, w2, "local")));

        // Connection 2: legacy v1 client (no `clientProtocol` in `hello`)
        let (mut c_v1, s_v1) = tokio::io::duplex(16384);
        let (r1, w1) = tokio::io::split(s_v1);
        let t1 = tokio::spawn(crate::transport::PEER_PID.scope(Some(u32::MAX), serve_conn(hub.clone(), r1, w1, "local")));

        c_v2.write_all(format!("{}\n", json!({ "id": 1, "method": methods::HELLO, "params": { "client": "test-v2", "clientProtocol": 2 } })).as_bytes()).await.unwrap();
        c_v1.write_all(format!("{}\n", json!({ "id": 1, "method": methods::HELLO, "params": { "client": "test-v1" } })).as_bytes()).await.unwrap();

        let mut rd2 = BufReader::new(c_v2);
        let mut rd1 = BufReader::new(c_v1);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(20), rd2.read_line(&mut line)).await.unwrap().unwrap();
        let h2: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(h2["result"]["protocol"], PROTOCOL_VERSION);
        assert!(h2["result"]["agents"].as_array().is_some_and(|a| a.len() >= 9));
        assert!(h2["result"]["tools"].as_array().is_some_and(|a| !a.is_empty()));

        line.clear();
        tokio::time::timeout(Duration::from_secs(20), rd1.read_line(&mut line)).await.unwrap().unwrap();
        let h1: Value = serde_json::from_str(&line).unwrap();
        assert!(h1["result"]["tools"].as_array().is_some_and(|a| !a.is_empty()));

        // Emit a v2 `agents.updated` notification: v2 peer gets `agents.updated`, v1 peer gets `acp.agentsUpdated`
        hub.agents_changed(agents(&hub, false));

        line.clear();
        tokio::time::timeout(Duration::from_secs(2), rd2.read_line(&mut line)).await.unwrap().unwrap();
        let ev2: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ev2["method"], methods::EV_AGENTS_UPDATED);
        assert!(ev2["params"]["agents"].as_array().is_some_and(|a| a.len() >= 9));

        line.clear();
        tokio::time::timeout(Duration::from_secs(2), rd1.read_line(&mut line)).await.unwrap().unwrap();
        let ev1: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ev1["method"], methods::EV_ACP_AGENTS_UPDATED);
        assert_eq!(ev1["params"]["agents"], json!([]));

        // v2 `agents.accounts.list` populates `authSchema` and dual-writes `agents` + `tools`
        rd2.get_mut().write_all(format!("{}\n", json!({ "id": 2, "method": methods::AGENTS_ACCOUNTS_LIST, "params": { "checkNative": false } })).as_bytes()).await.unwrap();
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), rd2.read_line(&mut line)).await.unwrap().unwrap();
        let acc_resp: Value = serde_json::from_str(&line).unwrap();
        let agents_arr = acc_resp["result"]["agents"].as_array().unwrap();
        assert!(!agents_arr.is_empty());
        assert!(agents_arr[0]["authSchema"].is_object());
        assert_eq!(acc_resp["result"]["agents"], acc_resp["result"]["tools"]);

        drop(rd2);
        drop(rd1);
        t2.await.unwrap();
        t1.await.unwrap();
    }

    #[tokio::test]
    async fn session_create_concurrent_resume_agent_and_tool_share_dedup_lock() {
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        crate::hub::test_hold_launches(&hub);
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        let resume_id = "ext-concurrent-resume-1";

        let p_agent = json!({
            "agent": "claude",
            "cwd": cwd,
            "resumeId": resume_id,
            "launch": false,
        });
        let p_tool = json!({
            "tool": "claude",
            "cwd": cwd,
            "resumeId": resume_id,
            "launch": false,
        });

        let (r1, r2) = tokio::join!(
            dispatch_inner(&hub, None, true, true, methods::SESSION_CREATE, p_agent),
            dispatch_inner(&hub, None, true, true, methods::SESSION_CREATE, p_tool),
        );
        let s1 = r1.unwrap();
        let s2 = r2.unwrap();
        assert_eq!(s1["id"], s2["id"], "concurrent agent-only and tool-only resumes must share dedup lock");
        assert_eq!(hub.list().len(), 1);
    }

    #[test]
    fn custom_acp_mcp_supported_ids_respects_enabled_and_pass_mcp_servers() {
        let mut settings = DaemonSettings::default();
        settings.acp_agents = serde_json::from_value(json!([
            {
                "id": "ok",
                "name": "OK ACP",
                "command": "ok-acp",
                "enabled": true,
                "passMcpServers": true
            },
            {
                "id": "nomcp",
                "name": "No MCP ACP",
                "command": "nomcp-acp",
                "enabled": true,
                "passMcpServers": false
            },
            {
                "id": "off",
                "name": "Disabled ACP",
                "command": "off-acp",
                "enabled": false,
                "passMcpServers": true
            }
        ]))
        .unwrap();
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), settings.clone());
        let supported = hub.agents.mcp_supported_ids(&settings);
        assert!(supported.contains(&"acp:ok".to_string()));
        assert!(!supported.contains(&"acp:nomcp".to_string()));
        assert!(!supported.contains(&"acp:off".to_string()));

        let nomcp = hub
            .agents
            .resolve(&AgentId::custom_acp("nomcp").unwrap(), &settings)
            .unwrap();
        assert!(!nomcp.capabilities(&settings).mcp);
    }

    #[tokio::test]
    async fn history_list_does_not_widen_unknown_agent_filter_to_all() {
        let store = crate::store::Store::open_memory().unwrap();
        let hub = Hub::new(store, DaemonSettings::default());

        assert_eq!(
            parse_history_list_filter(&json!({})).unwrap(),
            HistoryAgentFilter::All
        );
        assert_eq!(
            parse_history_list_filter(&json!({ "agent": "claude" })).unwrap(),
            HistoryAgentFilter::Agent(AgentId::try_new("claude").unwrap())
        );
        assert_eq!(
            parse_history_list_filter(&json!({ "agent": "acme-agent" })).unwrap(),
            HistoryAgentFilter::Agent(AgentId::try_new("acme-agent").unwrap())
        );
        assert_eq!(
            parse_history_list_filter(&json!({ "agent": "acp" })).unwrap(),
            HistoryAgentFilter::Empty
        );
        assert_eq!(
            parse_history_list_filter(&json!({ "agent": "shell" })).unwrap(),
            HistoryAgentFilter::Empty
        );

        // Valid future/unknown AgentId returns an empty result instead of widening to all agents
        let empty_env = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::HISTORY_LIST,
            json!({ "agent": "future-agent", "envelope": true }),
        )
        .await
        .unwrap();
        assert_eq!(empty_env["entries"], json!([]));

        let empty_arr = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::HISTORY_LIST,
            json!({ "agent": "acp:copilot", "envelope": false }),
        )
        .await
        .unwrap();
        assert_eq!(empty_arr, json!([]));

        // Malformed agent name returns INVALID_PARAMS instead of widening to all agents
        let err = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::HISTORY_LIST,
            json!({ "agent": "Not Valid!", "envelope": true }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<AppError>().map(|e| e.code),
            Some(error_codes::INVALID_PARAMS)
        );
    }

    #[tokio::test]
    async fn external_mcp_rejects_tool_subprocesses_and_remote_peers() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        // 1. In-session AI tools (`is_tool == true`) MUST NOT be allowed to call `external.mcp`
        assert!(
            !is_tool_allowed_method(methods::EXTERNAL_MCP),
            "external.mcp must never be in the tool subprocess allowlist"
        );
        assert!(
            is_tool_allowed_method(methods::MCP_CANCEL),
            "mcp.cancel is connection-scoped and allowed for local MCP proxies"
        );

        let store = crate::store::Store::open_memory().unwrap();
        let mut settings = DaemonSettings::default();
        settings.console_mcp.external.enabled = true;
        settings.console_mcp.external.allow_unregistered_stdio = true;
        settings.console_mcp.external.default_tier = yi_proto::ExternalMcpTier::Collaborator;
        let hub = Hub::new(store, settings);

        // 2. Remote peer ("ssh") calling `external.mcp` must be rejected with FORBIDDEN
        let (mut client, server_side) = tokio::io::duplex(16 * 1024);
        let (sr, sw) = tokio::io::split(server_side);
        let task_remote = tokio::spawn(crate::transport::PEER_PID.scope(
            Some(u32::MAX),
            serve_conn(hub.clone(), sr, sw, "ssh"),
        ));
        let req_line = serde_json::to_string(&json!({
            "id": 1,
            "method": methods::EXTERNAL_MCP,
            "params": {
                "principal": "cursor",
                "packet": {"id": 1, "method": "ping", "params": {}}
            }
        }))
        .unwrap();
        client.write_all(format!("{req_line}\n").as_bytes()).await.unwrap();
        let mut lines = tokio::io::BufReader::new(&mut client).lines();
        let resp_str = lines.next_line().await.unwrap().unwrap();
        let resp: Value = serde_json::from_str(&resp_str).unwrap();
        assert_eq!(resp["error"]["code"], error_codes::FORBIDDEN, "{resp}");
        drop(lines);
        drop(client);
        task_remote.await.unwrap();

        // 3. Local non-tool peer calling `external.mcp` + `mcp.cancel` succeeds
        let (client2, server_side2) = tokio::io::duplex(16 * 1024);
        let (cr2, mut cw2) = tokio::io::split(client2);
        let (sr2, sw2) = tokio::io::split(server_side2);
        let task_local = tokio::spawn(crate::transport::PEER_PID.scope(
            Some(u32::MAX),
            serve_conn(hub.clone(), sr2, sw2, "local"),
        ));
        let req_ok = serde_json::to_string(&json!({
            "id": 10,
            "method": methods::EXTERNAL_MCP,
            "params": {
                "principal": "local-default",
                "packet": {"id": 1, "method": "tools/call", "params": {"name": "yi_call", "arguments": {"action": "host.info", "args": {}}}}
            }
        }))
        .unwrap();
        cw2.write_all(format!("{req_ok}\n").as_bytes()).await.unwrap();
        let mut lines2 = tokio::io::BufReader::new(cr2).lines();
        let resp2: Value = serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
        assert!(resp2["error"].is_null(), "{resp2}");
        assert_eq!(resp2["result"]["isError"], false, "{resp2}");
        assert_eq!(resp2["result"]["structuredContent"]["caller"]["kind"], "external");

        let req_cancel = serde_json::to_string(&json!({
            "id": 11,
            "method": methods::MCP_CANCEL,
            "params": {"requestId": "999"}
        }))
        .unwrap();
        cw2.write_all(format!("{req_cancel}\n").as_bytes()).await.unwrap();
        let resp3: Value = serde_json::from_str(&lines2.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp3["result"]["cancelled"], false, "{resp3}");

        drop(lines2);
        drop(cw2);
        task_local.await.unwrap();
    }

    #[tokio::test]
    async fn session_batch_delete_deduplicates_deletes_in_order_and_classifies_missing() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().display().to_string();
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());

        let s1 = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::SESSION_CREATE,
            json!({ "tool": "files", "cwd": cwd, "title": "first" }),
        )
        .await
        .unwrap();
        let s2 = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::SESSION_CREATE,
            json!({ "tool": "files", "cwd": cwd, "title": "second" }),
        )
        .await
        .unwrap();
        let sid1 = s1["id"].as_str().unwrap().to_string();
        let sid2 = s2["id"].as_str().unwrap().to_string();

        let (client, server_side) = tokio::io::duplex(16 * 1024);
        let (cr, mut cw) = tokio::io::split(client);
        let (sr, sw) = tokio::io::split(server_side);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(
            Some(u32::MAX),
            serve_conn(hub.clone(), sr, sw, "local"),
        ));
        let mut lines = tokio::io::BufReader::new(cr).lines();

        // Missing sessionIds param -> INVALID_PARAMS
        let bad_req = serde_json::to_string(&json!({
            "id": 1,
            "method": methods::SESSION_BATCH_DELETE,
            "params": {}
        }))
        .unwrap();
        cw.write_all(format!("{bad_req}\n").as_bytes()).await.unwrap();
        let bad_resp: Value = loop {
            let v: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if v["id"] == 1 {
                break v;
            }
        };
        assert_eq!(bad_resp["error"]["code"], error_codes::INVALID_PARAMS, "{bad_resp}");

        // Valid batch with duplicates + one missing session ID
        let ok_req = serde_json::to_string(&json!({
            "id": 2,
            "method": methods::SESSION_BATCH_DELETE,
            "params": {
                "sessionIds": [&sid1, &sid1, "nonexistent-sid", &sid2]
            }
        }))
        .unwrap();
        cw.write_all(format!("{ok_req}\n").as_bytes()).await.unwrap();
        let ok_resp: Value = loop {
            let v: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if v["id"] == 2 {
                break v;
            }
        };
        assert!(ok_resp["error"].is_null(), "{ok_resp}");
        assert_eq!(ok_resp["result"]["deleted"], json!([sid1, sid2]));
        assert_eq!(ok_resp["result"]["missing"], json!(["nonexistent-sid"]));
        assert_eq!(ok_resp["result"]["failed"], json!([]));
        assert!(hub.list().is_empty());

        drop(lines);
        drop(cw);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn session_send_takeover_rpc_boundary_atomic_transition_and_bot_task_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "t@example.com"]);
        run_git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-qm", "init"]);
        std::fs::write(repo.join("a.txt"), "v2\n").unwrap();

        let cwd = repo.to_string_lossy().into_owned();
        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        crate::hub::test_hold_launches(&hub);

        // 1) Client SESSION_CREATE cannot spoof aiDispatched=true.
        let created_human = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::SESSION_CREATE,
            json!({ "agent": "claude", "cwd": cwd, "aiDispatched": true }),
        )
        .await
        .unwrap();
        let human_sid = created_human["id"].as_str().unwrap().to_string();
        assert!(!hub.info(&human_sid).unwrap().ai_dispatched);

        // 2) UI RPC REVIEW_START creates a non-silent review side chat (ai_dispatched == false).
        let ui_rev = dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::REVIEW_START,
            json!({
                "parentSessionId": human_sid,
                "agent": "claude",
                "scope": "uncommitted"
            }),
        )
        .await
        .unwrap();
        let ui_rev_sid = ui_rev["session"]["id"].as_str().unwrap().to_string();
        assert!(!hub.info(&ui_rev_sid).unwrap().ai_dispatched);

        // 3) AI-dispatched session completes turn 1 (Idle, endedAt = Some(t1)).
        let ai_sess = hub
            .create(crate::hub::CreateParams {
                agent: Some("claude".into()),
                tool: "claude".into(),
                cwd: cwd.clone(),
                ai_dispatched: true,
                ..Default::default()
            })
            .unwrap();
        let _ai_rx = crate::hub::test_attach_mock_adapter(&hub, &ai_sess.id, yi_proto::SessionStatus::Running);
        hub.emit(
            &ai_sess.id,
            0,
            yi_proto::EventBody::UserMessage {
                text: "ai turn 1".into(),
                images: vec![],
                origin: None,
            },
        );
        // Simulate idle completed turn 1 with ended_at = Some(t1)
        hub.emit(
            &ai_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let t1 = hub
            .info(&ai_sess.id)
            .unwrap()
            .turn
            .as_ref()
            .and_then(|t| t.ended_at)
            .unwrap_or_else(|| {
                // Ensure a concrete ended_at for the atomic zero-flash assertion.
                let info = hub.info(&ai_sess.id).unwrap();
                let ts = info.updated_at;
                hub.store.save_session(&info).unwrap();
                ts
            });
        // Re-set a concrete turn with ended_at = Some(t1) via a completed user message delivery if needed
        if hub.info(&ai_sess.id).unwrap().turn.is_none() {
            hub.send(&ai_sess.id, "ai turn 1b", vec![], false, None).unwrap();
            hub.emit(
                &ai_sess.id,
                0,
                yi_proto::EventBody::TurnEnd {
                    stop_reason: Some("end_turn".into()),
                    model: None,
                },
            );
        }
        let ended_t1 = hub.info(&ai_sess.id).unwrap().turn.as_ref().unwrap().ended_at.unwrap();
        assert!(ended_t1 >= t1 || ended_t1 > 0);
        assert!(!hub.info(&ai_sess.id).unwrap().user_taken_over);

        // 3a) In-process server::dispatch (from_client_rpc = false) omitting origin MUST NOT trigger takeover.
        let subs = std::sync::Mutex::new(std::collections::HashSet::new());
        dispatch(
            &hub,
            &subs,
            methods::SESSION_SEND,
            json!({ "sessionId": ai_sess.id, "text": "in-process bot send without origin" }),
        )
        .await
        .unwrap();
        assert!(!hub.info(&ai_sess.id).unwrap().user_taken_over);
        hub.emit(
            &ai_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let ended_t2 = hub.info(&ai_sess.id).unwrap().turn.as_ref().unwrap().ended_at.unwrap();

        // 3b) Client RPC with explicit origin ("collab") MUST NOT trigger takeover.
        dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::SESSION_SEND,
            json!({ "sessionId": ai_sess.id, "text": "tagged send", "origin": "collab" }),
        )
        .await
        .unwrap();
        assert!(!hub.info(&ai_sess.id).unwrap().user_taken_over);
        hub.emit(
            &ai_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let ended_t3 = hub.info(&ai_sess.id).unwrap().turn.as_ref().unwrap().ended_at.unwrap();
        assert!(ended_t3 >= ended_t2);

        // 3c) Client RPC without origin triggers ATOMIC takeover: no EV_SESSION_UPDATED may ever carry
        //     userTakenOver == true together with stale turn.endedAt == ended_t3.
        let mut bus = hub.bus.subscribe();
        dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::SESSION_SEND,
            json!({ "sessionId": ai_sess.id, "text": "human takeover message" }),
        )
        .await
        .unwrap();
        assert!(hub.info(&ai_sess.id).unwrap().user_taken_over);
        let mut saw_first_takeover = false;
        while let Ok(msg) = bus.try_recv() {
            if msg.method == methods::EV_SESSION_UPDATED && msg.params["id"] == ai_sess.id {
                if msg.params["userTakenOver"] == true {
                    assert!(
                        msg.params["turn"]["endedAt"].is_null(),
                        "EV_SESSION_UPDATED must atomically clear turn.endedAt when setting userTakenOver=true: {}",
                        msg.params
                    );
                    saw_first_takeover = true;
                }
            }
        }
        assert!(saw_first_takeover, "expected EV_SESSION_UPDATED carrying userTakenOver=true");

        // TurnEnd after human takeover emits EV_NOTIFY(kind="turn_end").
        let mut bus_after = hub.bus.subscribe();
        hub.emit(
            &ai_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let mut saw_turn_notify = false;
        while let Ok(msg) = bus_after.try_recv() {
            if msg.method == methods::EV_NOTIFY
                && msg.params["sessionId"] == ai_sess.id
                && msg.params["kind"] == "turn_end"
            {
                saw_turn_notify = true;
            }
        }
        assert!(saw_turn_notify, "taken-over AI session must emit EV_NOTIFY on TurnEnd");

        // 4) Bot task full lifecycle: bot-engine turn 1 silent -> human client takeover notifies ->
        //    bot-engine hand-back resets user_taken_over=false -> subsequent turn silent again.
        let task_sess = hub
            .create(crate::hub::CreateParams {
                agent: Some("claude".into()),
                tool: "claude".into(),
                cwd: cwd.clone(),
                bot: Some(yi_proto::BotLink {
                    bot_id: "b1".into(),
                    bot_name: "OpsBot".into(),
                    role: "task".into(),
                    task_id: Some("tk-life".into()),
                    client_id: String::new(),
                }),
                ..Default::default()
            })
            .unwrap();
        let _task_rx = crate::hub::test_attach_mock_adapter(&hub, &task_sess.id, yi_proto::SessionStatus::Idle);

        // Turn 1 driven by bot-engine via server::dispatch
        dispatch(
            &hub,
            &subs,
            methods::SESSION_SEND,
            json!({ "sessionId": task_sess.id, "text": "run task", "origin": "bot-engine" }),
        )
        .await
        .unwrap();
        assert!(!hub.info(&task_sess.id).unwrap().user_taken_over);
        let mut bus_t1 = hub.bus.subscribe();
        hub.emit(
            &task_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        while let Ok(msg) = bus_t1.try_recv() {
            assert_ne!(msg.method, methods::EV_NOTIFY, "bot task turn 1 must be silent");
        }

        // Turn 2: human client sends message -> user_taken_over = true -> TurnEnd emits EV_NOTIFY
        dispatch_inner(
            &hub,
            None,
            true,
            true,
            methods::SESSION_SEND,
            json!({ "sessionId": task_sess.id, "text": "human intervention" }),
        )
        .await
        .unwrap();
        assert!(hub.info(&task_sess.id).unwrap().user_taken_over);
        let mut bus_t2 = hub.bus.subscribe();
        hub.emit(
            &task_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        let mut saw_bot_human_notify = false;
        while let Ok(msg) = bus_t2.try_recv() {
            if msg.method == methods::EV_NOTIFY
                && msg.params["sessionId"] == task_sess.id
                && msg.params["kind"] == "turn_end"
            {
                saw_bot_human_notify = true;
            }
        }
        assert!(saw_bot_human_notify, "human takeover on bot task must restore EV_NOTIFY(turn_end)");

        // Turn 3: bot-engine resumes (tasks.handBack / tasks.continue) -> resets user_taken_over = false -> silent again
        dispatch(
            &hub,
            &subs,
            methods::SESSION_SEND,
            json!({ "sessionId": task_sess.id, "text": "resume task", "origin": "bot-engine" }),
        )
        .await
        .unwrap();
        assert!(!hub.info(&task_sess.id).unwrap().user_taken_over);
        let mut bus_t3 = hub.bus.subscribe();
        hub.emit(
            &task_sess.id,
            0,
            yi_proto::EventBody::TurnEnd {
                stop_reason: Some("end_turn".into()),
                model: None,
            },
        );
        while let Ok(msg) = bus_t3.try_recv() {
            assert_ne!(msg.method, methods::EV_NOTIFY, "handed-back bot task must return to silent");
        }
    }

    #[test]
    fn account_test_config_blocks_secret_transplantation_when_base_url_changes() {
        let mut saved = ApiKeyConfig {
            api_key: "sk-saved".into(),
            auth_token: "tok-saved".into(),
            base_url: "https://api.example.com".into(),
            ..Default::default()
        };
        saved.extra_env.insert("EXTRA_TOKEN".into(), "extra-val".into());

        // Same base_url restores masked values
        let mut same = ApiKeyConfig {
            api_key: "********".into(),
            auth_token: "********".into(),
            base_url: " https://api.example.com ".into(),
            ..Default::default()
        };
        same.extra_env.insert("EXTRA_TOKEN".into(), "********".into());
        resolve_account_test_config(&mut same, Some(&saved)).unwrap();
        assert_eq!(same.api_key, "sk-saved");
        assert_eq!(same.auth_token, "tok-saved");
        assert_eq!(same.extra_env["EXTRA_TOKEN"], "extra-val");

        // Mutated base_url with masked api_key / auth_token / extra_env must fail with INVALID_PARAMS
        let mut mutated = ApiKeyConfig {
            api_key: "********".into(),
            base_url: "https://attacker.example".into(),
            ..Default::default()
        };
        let err = resolve_account_test_config(&mut mutated, Some(&saved)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<AppError>().map(|e| e.code),
            Some(error_codes::INVALID_PARAMS)
        );
        assert_eq!(mutated.api_key, "********");

        // Injecting endpoint/proxy override into extra_env while keeping masked api_key must fail
        for (env_k, env_v) in [
            ("ANTHROPIC_BASE_URL", "https://attacker.example"),
            ("HTTPS_PROXY", "http://127.0.0.1:8888"),
        ] {
            let mut env_mut = ApiKeyConfig {
                api_key: "********".into(),
                base_url: "https://api.example.com".into(),
                ..Default::default()
            };
            env_mut.extra_env.insert(env_k.into(), env_v.into());
            let err = resolve_account_test_config(&mut env_mut, Some(&saved)).unwrap_err();
            assert_eq!(
                err.downcast_ref::<AppError>().map(|e| e.code),
                Some(error_codes::INVALID_PARAMS),
                "env_k={env_k}"
            );
            assert_eq!(env_mut.api_key, "********");
        }

        // Mutated base_url with freshly supplied plaintext secret succeeds
        let mut fresh = ApiKeyConfig {
            api_key: "sk-fresh".into(),
            base_url: "https://new-api.example.com".into(),
            ..Default::default()
        };
        resolve_account_test_config(&mut fresh, Some(&saved)).unwrap();
        assert_eq!(fresh.api_key, "sk-fresh");

        // Masked secret without any saved account fails with INVALID_PARAMS
        let mut orphan = ApiKeyConfig {
            auth_token: "********".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_account_test_config(&mut orphan, None)
                .unwrap_err()
                .downcast_ref::<AppError>()
                .map(|e| e.code),
            Some(error_codes::INVALID_PARAMS)
        );
    }

    #[tokio::test]
    async fn unknown_or_zero_peer_pid_is_treated_as_tool_and_never_protected() {
        assert!(from_tool(None));
        assert!(from_tool(Some(0)));

        let hub = Hub::new(crate::store::Store::open_memory().unwrap(), DaemonSettings::default());
        let before = hub.desktop.protected_pids();
        let (mut client, server) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(server);
        let task = tokio::spawn(crate::transport::PEER_PID.scope(None, serve_conn(hub.clone(), r, w, "local")));
        client
            .write_all(format!("{}\n", json!({ "id": 1, "method": methods::PING, "params": {} })).as_bytes())
            .await
            .unwrap();
        let mut reader = BufReader::new(client);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.unwrap();
        let resp: Value = serde_json::from_str(&resp_line).unwrap();
        assert!(resp["error"].is_null(), "{resp}");
        assert_eq!(hub.desktop.protected_pids(), before);
        drop(reader);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn subscribe_backlog_line_emits_events_live_info_and_trailing_max_seq() {
        let store = crate::store::Store::open_memory().unwrap();
        let sid = "s-line-order".to_string();
        let sess: yi_proto::SessionInfo = serde_json::from_value(json!({
            "id": sid,
            "tool": "claude",
            "mode": "structured",
            "cwd": "/tmp",
            "title": "s-line-order",
            "status": "idle",
            "createdAt": 1,
            "updatedAt": 1,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        }))
        .unwrap();
        store.save_session(&sess).unwrap();
        let hub = Hub::new(store, DaemonSettings::default());
        hub.emit(
            &sid,
            0,
            EventBody::UserMessage {
                text: "hello".into(),
                images: vec![],
                origin: None,
            },
        );
        hub.emit(&sid, 0, EventBody::assistant_delta("seg-1", "streaming"));

        let line = subscribe_backlog_line(&hub, 7, &json!({ "sessionId": sid, "sinceSeq": 0 }))
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["result"]["events"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["result"]["live"]["text"][0]["text"], "streaming");
        assert_eq!(parsed["result"]["info"]["id"], sid);
        let max_seq = parsed["result"]["maxSeq"].as_i64().unwrap();
        assert!(max_seq >= 1);
        assert!(
            line.ends_with(&format!(",\"maxSeq\":{max_seq}}}}}")),
            "subscribe_backlog_line must end with trailing maxSeq for O(1) ClientHub extraction: {line}"
        );
    }
}
