use super::{
    advance_sub_seq, error_code, error_detail, ClientHub, HostConn, NativeNotification, LOCAL_ID,
};
use crate::rpc::RpcConn;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use yi_proto::{error_codes, AppError, ErrorDetail, Notification};

impl ClientHub {
    /// After reconnecting, catch up events from the largest contiguous seq received for each session
    pub(super) async fn resubscribe(self: &Arc<Self>, id: &str, c: &Arc<HostConn>, rpc: &Arc<RpcConn>) {
        if !self.lifecycle.lock().unwrap().foreground {
            return;
        }
        Self::restore_paused_subs(c);
        let active_sid = self
            .lifecycle
            .lock()
            .unwrap()
            .active_session
            .as_ref()
            .filter(|(h, _)| h == id)
            .map(|(_, s)| s.clone());
        let mut subs: Vec<(String, i64)> = c
            .subs
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        if let Some(ref active) = active_sid {
            subs.sort_by_key(|(sid, _)| sid != active);
        }
        self.resubscribe_list(id, c, rpc, subs).await;
    }

    pub(super) async fn resubscribe_list(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        rpc: &Arc<RpcConn>,
        subs: Vec<(String, i64)>,
    ) {
        let retry = self.resubscribe_once(id, c, rpc, subs).await;
        if !retry.is_empty() && !rpc.is_closed() {
            let me = self.clone();
            let c = c.clone();
            let rpc = rpc.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if rpc.is_closed()
                    || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, &rpc))
                    || !me.lifecycle.lock().unwrap().foreground
                    || me.is_attempt_aborted(&c)
                {
                    return;
                }
                let _ = me.resubscribe_once(&id, &c, &rpc, retry).await;
            });
        }
    }

    async fn resubscribe_one(
        &self,
        id: &str,
        c: &HostConn,
        rpc: &Arc<RpcConn>,
        sid: String,
    ) -> Result<Option<(String, i64)>, ()> {
        let _sub_guard = c.sub_lock(&sid).lock_owned().await;
        if rpc.is_closed()
            || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc))
            || !self.lifecycle.lock().unwrap().foreground
            || self.is_attempt_aborted(c)
        {
            return Err(());
        }
        let Some(since) = c.subs.lock().unwrap().get(&sid).copied() else {
            // Unsubscribed or removed while waiting: do not resurrect the subscription on the daemon.
            return Ok(None);
        };
        let peer_proto = Self::peer_proto(c);
        match self
            .subscribe(c, rpc, json!({"sessionId": sid, "sinceSeq": since}), peer_proto)
            .await
        {
            Ok(raw) => {
                let mut r = crate::compat::normalize_response_for_proto(
                    yi_proto::methods::SESSION_SUBSCRIBE,
                    raw,
                    peer_proto,
                    None,
                );
                if let Some(max) = r["events"]
                    .as_array()
                    .and_then(|a| a.iter().filter_map(|e| e["seq"].as_i64()).max())
                {
                    if let Some(v) = c.subs.lock().unwrap().get_mut(&sid) {
                        if r["reset"].as_bool() == Some(true) {
                            *v = max;
                        } else {
                            *v = (*v).max(max).max(since);
                        }
                    }
                }
                r["sessionId"] = json!(sid);
                r["sinceSeq"] = json!(since);
                self.emit(json!({"type":"notification","hostId":id,
                    "method":"session.backlog","params":r}));
                Ok(None)
            }
            Err(e) => {
                if error_code(&e) == Some(error_codes::NOT_FOUND)
                    || error_detail(&e).is_some_and(|d| d.key == "session.notFound")
                    || e.to_string().contains("Session not found")
                {
                    c.subs.lock().unwrap().remove(&sid);
                    Ok(None)
                } else if !rpc.is_closed() && error_code(&e) != Some(error_codes::DISCONNECTED) {
                    Ok(Some((sid, since)))
                } else {
                    Ok(None)
                }
            }
        }
    }

    pub(super) async fn resubscribe_once(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        rpc: &Arc<RpcConn>,
        subs: Vec<(String, i64)>,
    ) -> Vec<(String, i64)> {
        if subs.is_empty() {
            return Vec::new();
        }
        let mut iter = subs.into_iter();
        let mut retry: Vec<(String, i64)> = Vec::new();
        // Recover the first session (sorted to the active session by `resubscribe`) first with full bandwidth.
        if let Some((first_sid, _)) = iter.next() {
            match self.resubscribe_one(id, c, rpc, first_sid).await {
                Ok(Some(item)) => retry.push(item),
                Ok(None) => {}
                Err(()) => return Vec::new(),
            }
        }
        let rest: Vec<(String, i64)> = iter.collect();
        if rest.is_empty() {
            return retry;
        }
        // Recover remaining background sessions with bounded concurrency (4) to cut multi-session reconnect RTTs.
        let sem = Arc::new(Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for (sid, _) in rest {
            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            if rpc.is_closed()
                || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc))
                || !self.lifecycle.lock().unwrap().foreground
                || self.is_attempt_aborted(c)
            {
                return Vec::new();
            }
            let me = self.clone();
            let hid = id.to_string();
            let conn = c.clone();
            let r = rpc.clone();
            set.spawn(async move {
                let _permit = permit;
                me.resubscribe_one(&hid, &conn, &r, sid).await
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(Some(item))) => retry.push(item),
                Ok(Ok(None)) => {}
                Ok(Err(())) => {
                    set.abort_all();
                    return Vec::new();
                }
                Err(_) => {}
            }
        }
        retry
    }

    pub(super) fn on_notify(self: &Arc<Self>, id: &str, c: &Arc<HostConn>, mut n: Notification) {
        let (cached_tools, cached_acp) = {
            let st = c.status.lock().unwrap();
            let tools = if n.method == yi_proto::methods::EV_ACP_AGENTS_UPDATED {
                st["hello"].get("tools").cloned()
            } else {
                None
            };
            let acp = if matches!(
                n.method.as_str(),
                yi_proto::methods::EV_TOOLS_UPDATING | yi_proto::methods::EV_AGENTS_UPDATING
            ) {
                st["hello"].get("acpAgents").cloned()
            } else {
                None
            };
            (tools, acp)
        };
        let (norm_method, norm_params) = crate::compat::normalize_notification(
            &n.method,
            n.params,
            cached_tools.as_ref(),
            cached_acp.as_ref(),
        );
        n.method = norm_method;
        n.params = norm_params;
        if n.method == "session.event" {
            if let (Some(sid), Some(seq)) = (
                n.params["sessionId"].as_str(),
                n.params["event"]["seq"].as_i64(),
            ) {
                let kind = n.params["event"]["kind"].as_str();
                let to_seq = n.params["event"]["toSeq"].as_i64();
                if let Some(v) = c.subs.lock().unwrap().get_mut(sid) {
                    *v = advance_sub_seq(*v, seq, kind, to_seq);
                }
            }
        } else if n.method == "session.removed" {
            if let Some(sid) = n.params["sessionId"].as_str() {
                c.subs.lock().unwrap().remove(sid);
            }
        } else if n.method == yi_proto::methods::EV_AGENTS_UPDATED {
            let mut st = c.status.lock().unwrap();
            if st["hello"].is_object() {
                if let Some(agents) = n.params.get("agents") {
                    st["hello"]["agents"] = agents.clone();
                    crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                    c.bump_agents_ver();
                } else if let Some(acp) = n.params.get("acpAgents") {
                    st["hello"]["acpAgents"] = acp.clone();
                    c.bump_agents_ver();
                }
            }
        } else if n.method == yi_proto::methods::EV_AGENTS_UPDATING {
            if let Some(agents) = n.params.get("agents").filter(|v| v.is_array()) {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["agents"] = agents.clone();
                    crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                    c.bump_agents_ver();
                }
            }
        }
        if n.method == "client.call" {
            // Remote control from a phone or yi-web, relayed by the local daemon only
            let me = self.clone();
            let c = c.clone();
            let local = id == LOCAL_ID;
            tokio::spawn(async move {
                let call_id = n.params["callId"].clone();
                let cmd = n.params["cmd"].as_str().unwrap_or("").to_string();
                let target = if local {
                    me.exts.lock().unwrap().iter().find(|e| e.handles(&cmd)).cloned()
                } else {
                    None
                };
                let r = match target {
                    Some(ext) => ext.call(&cmd, n.params["args"].clone()).await,
                    None => Err(AppError::unsupported(
                        "client.commandUnsupported",
                        format!("Desktop client cannot execute this command: {cmd}"),
                    )
                    .param("cmd", cmd.clone())
                    .into()),
                };
                let reply = match r {
                    Ok(v) => json!({"callId": call_id, "result": v}),
                    Err(e) => {
                        let mut o = json!({"callId": call_id, "error": format!("{e:#}")});
                        if let Some(code) = error_code(&e) {
                            o["errorCode"] = json!(code);
                        }
                        if let Some(d) = error_detail(&e) {
                            o["errorDetail"] = json!(d);
                        }
                        o
                    }
                };
                let rpc = c.rpc();
                if let Some(rpc) = rpc {
                    let _ = rpc.call("client.result", reply).await;
                }
            });
            return;
        }
        if n.method == "clientMcp.call" {
            // A tool call for this client's own MCP servers (e.g. Notes tools): answered here, never shown to the frontend
            let me = self.clone();
            let c = c.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                let call_id = n.params["callId"].clone();
                let server = n.params["server"].as_str().unwrap_or("");
                let target = me
                    .exts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|e| e.handles_mcp(server))
                    .cloned();
                let r = match target {
                    Some(ext) => ext.client_mcp(&id, n.params).await,
                    None => Err(AppError::unsupported(
                        "clientMcp.unavailable",
                        "This client does not provide MCP tools",
                    )
                    .into()),
                };
                let reply = match r {
                    Ok(v) => json!({"callId": call_id, "result": v}),
                    Err(e) => {
                        let mut o = json!({"callId": call_id, "error": format!("{e:#}")});
                        if let Some(code) = error_code(&e) {
                            o["errorCode"] = json!(code);
                        }
                        if let Some(d) = error_detail(&e) {
                            o["errorDetail"] = json!(d);
                        }
                        o
                    }
                };
                let rpc = c.rpc();
                if let Some(rpc) = rpc {
                    let _ = rpc.call("clientMcp.result", reply).await;
                }
            });
            return;
        }
        let exts: Vec<Arc<dyn crate::ext::Extension>> = self.exts.lock().unwrap().clone();
        for ext in exts {
            ext.observe(id, &n.method, &n.params);
        }
        if n.method == "resync" {
            let subs: Vec<(String, i64)> = c
                .subs
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let me = self.clone();
            let c = c.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                let rpc = c.rpc();
                if let Some(rpc) = rpc {
                    me.resubscribe_list(&id, &c, &rpc, subs).await;
                }
            });
            return;
        }
        if self.mobile_mode.load(Ordering::Acquire) {
            self.maybe_emit_native_notify(id, &n.method, &n.params);
        }
        self.emit(json!({"type":"notification","hostId":id,"method":n.method,"params":n.params}));
    }

    fn maybe_emit_native_notify(&self, host_id: &str, method: &str, p: &Value) {
        let Some(hook) = self.notify_hook.lock().unwrap().clone() else {
            return;
        };
        let prefs = self.settings.lock().unwrap().notify.clone();
        if !prefs.enabled {
            return;
        }
        let lc = self.lifecycle.lock().unwrap().clone();
        let host_name = self
            .host(host_id)
            .map(|h| h.name)
            .unwrap_or_else(|_| host_id.to_string());

        match method {
            "notify" => {
                let kind = p["kind"].as_str().unwrap_or("turn_end");
                let want = if kind == "permission" {
                    prefs.on_permission
                } else {
                    prefs.on_turn_end
                };
                if !want {
                    return;
                }
                let sid = p["sessionId"].as_str().unwrap_or("").to_string();
                let viewing = lc.foreground
                    && lc
                        .active_session
                        .as_ref()
                        .is_some_and(|(h, s)| h == host_id && s == &sid);
                if prefs.when != "always" && viewing {
                    return;
                }
                let (title, title_detail, body, body_detail) = if prefs.show_preview {
                    if kind == "rate_limit" && p["limit"].is_object() {
                        let name = p["limit"]["name"].as_str().unwrap_or("");
                        let at = p["limit"]["resumeAt"].as_i64();
                        let probing = p["limit"]["probing"].as_bool().unwrap_or(false);
                        let t = format!("{name} usage limit reached");
                        let td = Some(ErrorDetail::new("notify.usageLimitReached").param("name", name));
                        let (b, b_key) = if at.is_some() || probing {
                            ("Will continue automatically once the limit resets", "notify.usageLimitAutoContinue")
                        } else {
                            ("Will not continue automatically", "notify.usageLimitNoAutoContinue")
                        };
                        (t, td, b.to_string(), Some(ErrorDetail::new(b_key)))
                    } else {
                        (
                            p["title"].as_str().unwrap_or("Yi Console").to_string(),
                            p.get("titleDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                            p["body"].as_str().unwrap_or("").to_string(),
                            p.get("bodyDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                        )
                    }
                } else {
                    let t = if host_name.trim().is_empty() {
                        "Yi Console".to_string()
                    } else {
                        host_name.clone()
                    };
                    let (b, b_key) = match kind {
                        "permission" => ("A session is waiting for your approval", "notify.hiddenPermission"),
                        "rate_limit" => ("A session reached its usage limit", "notify.hiddenRateLimit"),
                        _ => ("New reply received", "notify.hiddenReply"),
                    };
                    (t, None, b.to_string(), Some(ErrorDetail::new(b_key)))
                };
                let parent_id = p["parentId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let side_chat = p["sideChat"].as_bool().unwrap_or(false) || p["review"].as_bool().unwrap_or(false);
                hook(NativeNotification {
                    host_id: host_id.to_string(),
                    host_name,
                    session_id: sid.clone(),
                    parent_id,
                    side_chat,
                    kind: kind.to_string(),
                    title,
                    title_detail,
                    body,
                    body_detail,
                    tag: format!("{host_id}::{sid}"),
                });
            }
            "bots.event" => {
                let ev = p;
                let Some(ev_type) = ev["type"].as_str() else { return };
                if ev_type != "bots.notify" && ev_type != "bots.attention" && ev_type != "bots.interaction" {
                    return;
                }
                if prefs.when != "always" && lc.foreground {
                    return;
                }
                let (title, title_detail, body, body_detail) = if prefs.show_preview {
                    if ev_type == "bots.notify" {
                        (
                            ev["title"].as_str().unwrap_or("Bot").to_string(),
                            ev.get("titleDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                            ev["body"].as_str().unwrap_or("").to_string(),
                            ev.get("bodyDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                        )
                    } else if ev_type == "bots.interaction" {
                        let title = ev["title"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| ev["botName"].as_str().filter(|s| !s.trim().is_empty()))
                            .unwrap_or("Bot")
                            .to_string();
                        let summary = ev["summary"].as_str().unwrap_or("").to_string();
                        (title, None, summary, None)
                    } else {
                        (
                            "Bot needs your attention".to_string(),
                            Some(ErrorDetail::new("notify.botAttention")),
                            ev["text"].as_str().unwrap_or("").to_string(),
                            None,
                        )
                    }
                } else {
                    let t = if host_name.trim().is_empty() {
                        "Yi Console".to_string()
                    } else {
                        host_name.clone()
                    };
                    (
                        t,
                        None,
                        "New Bot notification".to_string(),
                        Some(ErrorDetail::new("notify.hiddenBot")),
                    )
                };
                let sid = ev["sessionId"].as_str().unwrap_or("").to_string();
                let bot_id = ev["botId"].as_str().unwrap_or("");
                let tag = if !sid.is_empty() {
                    format!("{host_id}::{sid}")
                } else {
                    format!("{host_id}::bot::{bot_id}")
                };
                hook(NativeNotification {
                    host_id: host_id.to_string(),
                    host_name,
                    session_id: sid,
                    parent_id: None,
                    side_chat: false,
                    kind: "bot".into(),
                    title,
                    title_detail,
                    body,
                    body_detail,
                    tag,
                });
            }
            _ => {}
        }
    }
}
