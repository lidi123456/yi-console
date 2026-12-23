use super::{
    error_code, error_detail, fatal_code, AttemptOutcome, BoundRpc, BoxR, BoxW, Bulk, BulkLane,
    ClientHub, HostConn, ReconnectOutcome,
};
use crate::hosts::{HostConfig, HostKind};
use crate::rpc::RpcConn;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;
use yi_proto::{error_codes, AppError, ErrorDetail, Notification, DAEMON_VERSION};

impl ClientHub {
    async fn clear_bulk_if_unowned(c: &HostConn, target_conn_id: Option<u64>) {
        let mut b = c.bulk.lock().await;
        let matches_conn = target_conn_id.is_none_or(|cid| b.conn_id == 0 || b.conn_id == cid);
        if c.rpc.lock().unwrap().is_none() && matches_conn {
            b.close_all();
            *b = Bulk::default();
        }
    }

    pub(super) async fn teardown_conn(c: &Arc<HostConn>) {
        let Some((bound, ssh, ctrl)) = c.take_transport_handles_matching(None) else {
            return;
        };
        drop(ctrl);
        drop(ssh);
        {
            let mut b = c.bulk.lock().await;
            b.close_all();
            *b = Bulk::default();
        }
        if let Some(bound) = bound {
            bound.rpc.close();
        }
    }

    pub(super) async fn teardown_if_same(c: &Arc<HostConn>, expected: &Arc<RpcConn>) -> bool {
        let Some((bound, ssh, ctrl)) = c.take_transport_handles_matching(Some(expected)) else {
            return false;
        };
        let target_conn_id = bound.as_ref().map(|b| b.conn_id);
        drop(ctrl);
        drop(ssh);
        // Wait for bulk cleanup while the caller still holds reconnect closed; close rpc last so
        // ensure_loop cannot start a replacement connection while old bulk/ssh handles are tearing down.
        Self::clear_bulk_if_unowned(c, target_conn_id).await;
        if let Some(bound) = bound {
            bound.rpc.close();
        }
        true
    }

    pub(super) fn restore_paused_subs(c: &HostConn) {
        let paused: Vec<(String, i64)> = {
            let mut g = c.paused_subs.lock().unwrap();
            std::mem::take(&mut *g)
        };
        if !paused.is_empty() {
            let mut subs = c.subs.lock().unwrap();
            for (sid, seq) in paused {
                let e = subs.entry(sid).or_insert(0);
                *e = (*e).max(seq);
            }
        }
    }

    async fn probe_rpc(rpc: &RpcConn, timeout: Duration) -> bool {
        match tokio::time::timeout(
            timeout,
            rpc.call_timeout(yi_proto::methods::PING, json!({}), timeout),
        )
        .await
        {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => error_code(&e) == Some(yi_proto::error_codes::METHOD_NOT_FOUND),
            Err(_) => false,
        }
    }

    pub(super) async fn apply_client_state_rpc(c: &HostConn, rpc: &RpcConn, background: bool) {
        if !background {
            Self::restore_paused_subs(c);
        }
        if c.legacy_no_client_state.load(Ordering::Acquire) {
            if background {
                let list: Vec<(String, i64)> = c.subs.lock().unwrap().drain().collect();
                if !list.is_empty() {
                    c.paused_subs.lock().unwrap().extend(list.iter().cloned());
                    for (sid, _) in list {
                        let _ = rpc
                            .call_timeout(
                                yi_proto::methods::SESSION_UNSUBSCRIBE,
                                json!({ "sessionId": sid }),
                                Duration::from_secs(5),
                            )
                            .await;
                    }
                }
            }
            return;
        }
        match tokio::time::timeout(
            Duration::from_secs(5),
            rpc.call_timeout(
                yi_proto::methods::CLIENT_STATE,
                json!({ "background": background }),
                Duration::from_secs(5),
            ),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) if error_code(&e) == Some(yi_proto::error_codes::METHOD_NOT_FOUND) => {
                c.legacy_no_client_state.store(true, Ordering::SeqCst);
                if background {
                    let list: Vec<(String, i64)> = c.subs.lock().unwrap().drain().collect();
                    if !list.is_empty() {
                        c.paused_subs.lock().unwrap().extend(list.iter().cloned());
                        for (sid, _) in list {
                            let _ = rpc
                                .call_timeout(
                                    yi_proto::methods::SESSION_UNSUBSCRIBE,
                                    json!({ "sessionId": sid }),
                                    Duration::from_secs(5),
                                )
                                .await;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn set_lifecycle_state(&self, foreground: bool, active_session: Option<(String, String)>) -> bool {
        let (changed, schedule_secs) = {
            let mut lc = self.lifecycle.lock().unwrap();
            let prev = lc.foreground;
            lc.foreground = foreground;
            if foreground {
                lc.background_since = None;
                if active_session.is_some() {
                    lc.active_session = active_session;
                }
            } else {
                lc.active_session = None;
                if prev {
                    lc.background_since = Some(Instant::now());
                    self.adaptive_hb.lock().unwrap().on_enter_background();
                }
            }
            let secs = if foreground || lc.suspended || !lc.network_available {
                0
            } else {
                let elapsed = lc.background_since.map_or(0, |t| t.elapsed().as_secs());
                self.adaptive_hb.lock().unwrap().current_secs(&lc.network_kind, elapsed)
            };
            (prev != foreground, secs)
        };
        if changed {
            if foreground {
                let conns: Vec<Arc<HostConn>> = self.conns.lock().unwrap().values().cloned().collect();
                for c in conns {
                    Self::restore_paused_subs(&c);
                }
            }
            self.apply_stream_policy_all();
            self.schedule_heartbeat_hook(schedule_secs);
        }
        changed
    }

    pub(super) fn is_attempt_aborted(&self, c: &HostConn) -> bool {
        c.stop.load(Ordering::SeqCst) || self.lifecycle.lock().unwrap().suspended
    }

    async fn wait_aborted(&self, c: &HostConn) {
        loop {
            let kick = c.kick.notified();
            tokio::pin!(kick);
            kick.as_mut().enable();
            if self.is_attempt_aborted(c) {
                return;
            }
            kick.await;
        }
    }

    async fn sync_rpc_lifecycle(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        rpc: &Arc<RpcConn>,
        resubscribe_on_fg: bool,
    ) {
        let should_resub = {
            let _guard = c.client_state_lock.lock().await;
            loop {
                if rpc.is_closed() || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc)) {
                    return;
                }
                let (fg, suspended) = {
                    let lc = self.lifecycle.lock().unwrap();
                    (lc.foreground, lc.suspended)
                };
                if suspended || c.stop.load(Ordering::SeqCst) {
                    let _ = Self::teardown_if_same(c, rpc).await;
                    return;
                }
                if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                    ctrl.set_policy(self.stream_policy());
                }
                Self::apply_client_state_rpc(c, rpc, !fg).await;
                let (fg_after, susp_after) = {
                    let lc = self.lifecycle.lock().unwrap();
                    (lc.foreground, lc.suspended)
                };
                if susp_after || c.stop.load(Ordering::SeqCst) {
                    let _ = Self::teardown_if_same(c, rpc).await;
                    return;
                }
                if fg_after != fg {
                    continue;
                }
                break fg && resubscribe_on_fg;
            }
        };
        if should_resub
            && c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc))
            && !self.is_attempt_aborted(c)
        {
            self.resubscribe(id, c, rpc).await;
        }
    }

    pub fn set_lifecycle(self: &Arc<Self>, foreground: bool, active_session: Option<(String, String)>) {
        if !self.mobile_mode.load(Ordering::Acquire) {
            return;
        }
        if !self.set_lifecycle_state(foreground, active_session) {
            return;
        }
        let hosts: Vec<(String, Arc<HostConn>, Arc<RpcConn>)> = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, c)| c.rpc().filter(|r| !r.is_closed()).map(|r| (id.clone(), c.clone(), r)))
            .collect();
        for (id, c, rpc) in hosts {
            let me = self.clone();
            tokio::spawn(async move {
                me.sync_rpc_lifecycle(&id, &c, &rpc, true).await;
            });
        }
    }

    pub fn set_ui_state(
        self: &Arc<Self>,
        foreground: Option<bool>,
        active_session: Option<Option<(String, String)>>,
        lang: Option<String>,
    ) {
        let mut cancel_tag: Option<String> = None;
        {
            let mut lc = self.lifecycle.lock().unwrap();
            if let Some(l) = lang {
                if !l.trim().is_empty() {
                    lc.lang = l;
                }
            }
            if let Some(next) = active_session.clone() {
                lc.active_session = next;
            }
            let fg_effective = foreground.unwrap_or(lc.foreground);
            if fg_effective {
                if let Some((ref hid, ref sid)) = lc.active_session {
                    cancel_tag = Some(format!("{hid}::{sid}"));
                }
            }
        }
        if let Some(fg) = foreground {
            self.set_lifecycle(fg, active_session.flatten());
        }
        if let Some(tag) = cancel_tag {
            if let Some(hook) = self.cancel_notify_hook.lock().unwrap().clone() {
                hook(&tag);
            }
        }
    }

    pub fn on_foreground_resume(self: &Arc<Self>, suspended_secs: u64) {
        let was_suspended = {
            let mut lc = self.lifecycle.lock().unwrap();
            let was = lc.suspended;
            if lc.foreground && !was && lc.last_resume_at.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return;
            }
            lc.last_resume_at = Some(Instant::now());
            lc.suspended = false;
            was
        };
        let force_teardown = was_suspended || (!self.has_bg_service.load(Ordering::Acquire) && suspended_secs >= 20);
        self.set_lifecycle_state(true, None);
        self.emit(json!({ "type": "lifecycle.resumed", "suspendedSecs": suspended_secs }));

        if !self.lifecycle.lock().unwrap().network_available {
            return;
        }

        let hosts = self.store.lock().unwrap().hosts.clone();
        for h in hosts {
            if !self.local_supported && h.kind == HostKind::Local {
                continue;
            }
            let c = self.conn(&h.id);
            c.reset_backoff.store(true, Ordering::SeqCst);
            if let Some(rpc) = c.rpc().filter(|r| !r.is_closed()) {
                let me = self.clone();
                let hid = h.id.clone();
                tokio::spawn(async move {
                    if force_teardown {
                        if Self::teardown_if_same(&c, &rpc).await {
                            c.reset_backoff.store(true, Ordering::SeqCst);
                            c.kick.notify_waiters();
                        }
                        return;
                    }
                    if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                        ctrl.ping_now();
                    }
                    if Self::probe_rpc(&rpc, Duration::from_millis(1500)).await {
                        me.sync_rpc_lifecycle(&hid, &c, &rpc, true).await;
                    } else if Self::teardown_if_same(&c, &rpc).await {
                        c.reset_backoff.store(true, Ordering::SeqCst);
                        c.kick.notify_waiters();
                    }
                });
            } else if h.auto_connect && !c.stop.load(Ordering::SeqCst) {
                if c.running.load(Ordering::SeqCst) {
                    c.kick.notify_waiters();
                } else if c.status.lock().unwrap()["code"].is_null() {
                    self.clone().ensure_loop(&h.id, None);
                }
            }
        }
    }

    pub fn on_background_suspend(&self) {
        {
            let mut lc = self.lifecycle.lock().unwrap();
            lc.suspended = true;
            lc.foreground = false;
            lc.active_session = None;
            lc.background_since.get_or_insert_with(Instant::now);
        }
        self.apply_stream_policy_all();
        self.schedule_heartbeat_hook(0);
    }

    pub fn suspend_and_disconnect(&self) {
        self.on_background_suspend();
        let list: Vec<(String, Arc<HostConn>)> = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, c) in list {
            let (bound, ssh, ctrl) = c
                .take_transport_handles_matching(None)
                .unwrap_or((None, None, None));
            let target_conn_id = bound.as_ref().map(|b| b.conn_id);
            drop(ctrl);
            drop(ssh);
            if let Some(bound) = bound {
                bound.rpc.close();
            }
            if let Some(cid) = target_conn_id {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let c_bulk = c.clone();
                    rt.spawn(async move {
                        Self::clear_bulk_if_unowned(&c_bulk, Some(cid)).await;
                    });
                }
            }
            c.kick.notify_waiters();
            let active_st = matches!(
                c.status.lock().unwrap()["status"].as_str(),
                Some("connected" | "connecting")
            );
            if active_st {
                self.set_status(&id, json!({"status":"disconnected"}));
            }
        }
    }

    pub fn on_network_changed(self: &Arc<Self>, available: bool, kind: String) {
        let (suspended, hb_secs) = {
            let mut lc = self.lifecycle.lock().unwrap();
            lc.network_available = available;
            lc.network_kind = if kind.is_empty() { "other".into() } else { kind };
            let secs = if lc.suspended || !available || lc.foreground {
                0
            } else {
                let elapsed = lc.background_since.map_or(0, |t| t.elapsed().as_secs());
                self.adaptive_hb.lock().unwrap().current_secs(&lc.network_kind, elapsed)
            };
            (lc.suspended, secs)
        };
        self.schedule_heartbeat_hook(hb_secs);
        if !available || suspended {
            return;
        }
        let hosts = self.store.lock().unwrap().hosts.clone();
        for h in hosts {
            if !self.local_supported && h.kind == HostKind::Local {
                continue;
            }
            let c = self.conn(&h.id);
            c.reset_backoff.store(true, Ordering::SeqCst);
            if let Some(rpc) = c.rpc().filter(|r| !r.is_closed()) {
                let me = self.clone();
                let hid = h.id.clone();
                tokio::spawn(async move {
                    if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                        ctrl.ping_now();
                    }
                    if Self::probe_rpc(&rpc, Duration::from_secs(2)).await {
                        me.sync_rpc_lifecycle(&hid, &c, &rpc, true).await;
                    } else if Self::teardown_if_same(&c, &rpc).await {
                        c.reset_backoff.store(true, Ordering::SeqCst);
                        c.kick.notify_waiters();
                    }
                });
            } else if h.auto_connect && !c.stop.load(Ordering::SeqCst) {
                if c.running.load(Ordering::SeqCst) {
                    c.kick.notify_waiters();
                } else if c.status.lock().unwrap()["code"].is_null() {
                    self.clone().ensure_loop(&h.id, None);
                }
            }
        }
    }

    pub async fn on_heartbeat_tick(self: &Arc<Self>) -> u64 {
        let (fg, suspended, net_ok, kind, bg_elapsed) = {
            let lc = self.lifecycle.lock().unwrap();
            (
                lc.foreground,
                lc.suspended,
                lc.network_available,
                lc.network_kind.clone(),
                lc.background_since.map_or(0, |t| t.elapsed().as_secs()),
            )
        };
        if fg || suspended || !net_ok {
            return 0;
        }
        let (hosts, has_auto) = {
            let st = self.store.lock().unwrap();
            let mut connected = Vec::new();
            let mut has_auto = false;
            for h in &st.hosts {
                if !self.local_supported && h.kind == HostKind::Local {
                    continue;
                }
                if h.auto_connect {
                    has_auto = true;
                }
                let c = self.conn(&h.id);
                if let Some(rpc) = c.rpc().filter(|r| !r.is_closed()) {
                    connected.push((c, rpc));
                }
            }
            (connected, has_auto)
        };
        if hosts.is_empty() {
            return if has_auto {
                self.adaptive_hb.lock().unwrap().current_secs(&kind, bg_elapsed)
            } else {
                0
            };
        }
        let mut handles = Vec::with_capacity(hosts.len());
        for (c, rpc) in hosts {
            if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                ctrl.ping_now();
            }
            handles.push(tokio::spawn(async move {
                let alive = Self::probe_rpc(&rpc, Duration::from_secs(10)).await;
                if !alive && Self::teardown_if_same(&c, &rpc).await {
                    c.reset_backoff.store(true, Ordering::SeqCst);
                    c.kick.notify_waiters();
                }
                alive
            }));
        }
        let mut any_ok = false;
        let mut any_fail = false;
        for h in handles {
            match h.await {
                Ok(true) => any_ok = true,
                _ => any_fail = true,
            }
        }
        let (fg_now, susp_now, net_now, kind_now, elapsed_now) = {
            let lc = self.lifecycle.lock().unwrap();
            (
                lc.foreground,
                lc.suspended,
                lc.network_available,
                lc.network_kind.clone(),
                lc.background_since.map_or(0, |t| t.elapsed().as_secs()),
            )
        };
        if fg_now || susp_now || !net_now {
            return 0;
        }
        let mut hb = self.adaptive_hb.lock().unwrap();
        if any_fail && !any_ok {
            hb.record_fail(&kind_now)
        } else if any_fail {
            hb.current_secs(&kind_now, elapsed_now)
        } else {
            hb.record_ok(&kind_now, elapsed_now)
        }
    }

    pub fn stop_all(&self) {
        let list: Vec<Arc<HostConn>> = self.conns.lock().unwrap().values().cloned().collect();
        for c in list {
            c.stop.store(true, Ordering::SeqCst);
            c.kick.notify_waiters();
            c.stream_ctrl.lock().unwrap().take();
            if let Some(bound) = c.rpc.lock().unwrap().take() {
                bound.rpc.close();
            }
            if let Some(mut ch) = c.child.lock().unwrap().take() {
                let _ = ch.start_kill();
            }
        }
        self.forwards.lock().unwrap().clear();
        self.devtools.lock().unwrap().clear();
    }

    pub(super) async fn disconnect(&self, id: &str) {
        self.cancel_upgrade(id);
        let c = self.conn(id);
        c.stop.store(true, Ordering::SeqCst);
        c.kick.notify_waiters();
        Self::teardown_conn(&c).await;
        let prefix = format!("{id}/");
        self.devtools.lock().unwrap().retain(|k, _| !k.starts_with(&prefix));
        let child = c.child.lock().unwrap().take();
        if let Some(mut ch) = child {
            let _ = ch.start_kill();
        }
    }

    async fn wait_if_paused(&self, c: &HostConn) -> bool {
        let mut waited = false;
        loop {
            if c.stop.load(Ordering::SeqCst) {
                return waited;
            }
            let kick = c.kick.notified();
            tokio::pin!(kick);
            kick.as_mut().enable();
            if !self.is_reconnect_paused() || c.stop.load(Ordering::SeqCst) {
                return waited;
            }
            kick.await;
            waited = true;
        }
    }

    async fn finish_aborted_step(
        &self,
        id: &str,
        c: &Arc<HostConn>,
        first: &mut Option<oneshot::Sender<Result<Value>>>,
    ) -> bool {
        Self::teardown_conn(c).await;
        if let Some(tx) = first.take() {
            let _ = tx.send(Ok(json!({"status":"disconnected"})));
        }
        if c.stop.load(Ordering::SeqCst) {
            return true;
        }
        self.set_status(id, json!({"status":"disconnected"}));
        false
    }

    pub(super) fn ensure_loop(self: Arc<Self>, id: &str, first: Option<oneshot::Sender<Result<Value>>>) {
        let c = self.conn(id);
        if c.running.swap(true, Ordering::SeqCst) {
            if let Some(tx) = first {
                let _ = tx.send(Ok(c.status.lock().unwrap().clone()));
            }
            return;
        }
        let id = id.to_string();
        tokio::spawn(async move {
            let mut first = first;
            let mut backoff = 1u64;
            loop {
                if self.wait_if_paused(&c).await {
                    backoff = 1;
                }
                if c.stop.load(Ordering::SeqCst) {
                    break;
                }
                self.set_status(&id, json!({"status":"connecting"}));
                let conn_id = self.conn_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let config_ver = c.config_ver.load(Ordering::SeqCst);
                match self.attempt(&id, &c, conn_id, config_ver).await {
                    Ok(AttemptOutcome::Connected(rpc, status)) => {
                        backoff = 1;
                        let kick = c.kick.notified();
                        tokio::pin!(kick);
                        kick.as_mut().enable();
                        if self.is_attempt_aborted(&c) {
                            rpc.close();
                            if self.finish_aborted_step(&id, &c, &mut first).await {
                                break;
                            }
                        } else {
                            if let Some(tx) = first.take() {
                                let _ = tx.send(Ok(status));
                            }
                            if !rpc.is_closed() {
                                tokio::select! {
                                    _ = rpc.wait_closed() => {}
                                    _ = kick => {}
                                }
                            }
                            rpc.close();
                            Self::teardown_conn(&c).await;
                            if c.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            if self.is_reconnect_paused() {
                                self.set_status(&id, json!({"status":"disconnected"}));
                            } else {
                                self.set_status(
                                    &id,
                                    json!({
                                        "status": "disconnected",
                                        "error": "Connection lost, reconnecting...",
                                        "errorDetail": ErrorDetail::new("host.connectionLostReconnecting"),
                                    }),
                                );
                            }
                        }
                    }
                    Ok(AttemptOutcome::Aborted) => {
                        backoff = 1;
                        if self.finish_aborted_step(&id, &c, &mut first).await {
                            break;
                        }
                    }
                    Err(e) => {
                        let ssh_was_opened = c.ssh.lock().unwrap().take().is_some();
                        Self::teardown_conn(&c).await;
                        if self.is_attempt_aborted(&c) {
                            if self.finish_aborted_step(&id, &c, &mut first).await {
                                break;
                            }
                        } else {
                            let msg = format!("{e:#}");
                            let detail = error_detail(&e);
                            let code = fatal_code(&e, &msg);
                            let is_ssh = self.host(&id).is_ok_and(|h| h.kind == HostKind::Ssh);
                            self.handle_reconnect_failure_during_upgrade(
                                &id,
                                conn_id,
                                config_ver,
                                &msg,
                                detail.clone(),
                                code,
                                is_ssh,
                                ssh_was_opened,
                            );
                            let mut st = json!({"status":"error","error":msg,"code":code});
                            if let Some(ref d) = detail {
                                st["errorDetail"] = json!(d);
                            }
                            self.set_status(&id, st);
                            if let Some(tx) = first.take() {
                                let _ = tx.send(Err(e));
                            }
                            if code.is_some() {
                                break;
                            }
                        }
                    }
                }
                if self.wait_if_paused(&c).await {
                    backoff = 1;
                    continue;
                }
                if c.stop.load(Ordering::SeqCst) {
                    break;
                }
                if c.reset_backoff.swap(false, Ordering::SeqCst) {
                    backoff = 1;
                    continue;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    _ = c.kick.notified() => {
                        if c.reset_backoff.swap(false, Ordering::SeqCst) {
                            backoff = 1;
                            continue;
                        }
                    }
                }
                backoff = if c.reset_backoff.swap(false, Ordering::SeqCst) {
                    1
                } else {
                    (backoff * 2).min(30)
                };
            }
            c.running.store(false, Ordering::SeqCst);
            if c.stop.load(Ordering::SeqCst) {
                self.set_status(&id, json!({"status":"disconnected"}));
            }
        });
    }

    async fn attempt(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        conn_id: u64,
        config_ver: u64,
    ) -> Result<AttemptOutcome> {
        c.stream_ctrl.lock().unwrap().take();
        c.legacy_no_client_state.store(false, Ordering::SeqCst);
        let h = self.host(id)?;
        let (r, w) = self.open_transport(&h, c, conn_id, config_ver).await?;
        self.finish_attempt(id, &h, c, conn_id, config_ver, r, w).await
    }

    pub(super) async fn finish_attempt(
        self: &Arc<Self>,
        id: &str,
        h: &HostConfig,
        c: &Arc<HostConn>,
        conn_id: u64,
        config_ver: u64,
        r: BoxR,
        w: BoxW,
    ) -> Result<AttemptOutcome> {
        if self.is_attempt_aborted(c) {
            drop((r, w));
            Self::teardown_conn(c).await;
            return Ok(AttemptOutcome::Aborted);
        }
        let me = self.clone();
        let hid = id.to_string();
        let conn = c.clone();
        let rpc = RpcConn::start(
            r,
            w,
            Arc::new(move |n: Notification| me.on_notify(&hid, &conn, n)),
        );
        let hello = {
            let hello_fut = rpc.call(
                "hello",
                json!({"client": "yi-console", "clientProtocol": yi_proto::PROTOCOL_VERSION}),
            );
            tokio::select! {
                res = hello_fut => match res {
                    Ok(v) => v,
                    Err(e) => {
                        rpc.close();
                        if self.is_attempt_aborted(c) {
                            Self::teardown_conn(c).await;
                            return Ok(AttemptOutcome::Aborted);
                        }
                        return Err(e);
                    }
                },
                _ = self.wait_aborted(c) => {
                    rpc.close();
                    Self::teardown_conn(c).await;
                    return Ok(AttemptOutcome::Aborted);
                }
            }
        };
        let peer_proto = hello["protocol"].as_u64().unwrap_or(1) as u32;
        c.protocol_version.store(peer_proto, Ordering::SeqCst);
        let hello = crate::compat::normalize_hello(hello);
        if self.is_attempt_aborted(c) {
            rpc.close();
            Self::teardown_conn(c).await;
            return Ok(AttemptOutcome::Aborted);
        }
        if config_ver != c.config_ver.load(Ordering::SeqCst) {
            rpc.close();
            c.ssh.lock().unwrap().take();
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "host.configUpdatedReconnecting",
                "Host configuration updated, reconnecting...",
            )
            .into());
        }
        if let Some(old) = c.rpc.lock().unwrap().replace(BoundRpc {
            conn_id,
            config_ver,
            rpc: rpc.clone(),
        }) {
            old.rpc.close();
        }
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        self.client_hello(&rpc).await;
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        let fg = self.lifecycle.lock().unwrap().foreground;
        if !fg {
            self.sync_rpc_lifecycle(id, c, &rpc, false).await;
            if self.is_attempt_aborted(c) {
                let _ = Self::teardown_if_same(c, &rpc).await;
                rpc.close();
                if !self.has_newer_live_conn(c, conn_id, config_ver) {
                    self.clear_stale_waiting_upgrade(id);
                }
                return Ok(AttemptOutcome::Aborted);
            }
        }
        // The same version string can still be two different builds (builds from copied sources are all +dev, and uncommitted changes keep the commit hash), so compare the build time too
        let mismatch = hello["daemonVersion"].as_str() != Some(DAEMON_VERSION)
            || hello["buildTime"].as_u64().unwrap_or(0) != yi_proto::build_time();
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        let status = json!({
            "status": "connected",
            "hello": hello,
            "versionMismatch": mismatch,
            "clientVersion": DAEMON_VERSION,
        });
        // Publish connected status before evaluating/spawning auto_upgrade so auto_upgrade's
        // still_valid check never races against the prior "connecting" status.
        self.set_status(id, status.clone());
        match h.kind {
            HostKind::Local => {
                tokio::spawn(self.clone().sync_proxy_hosts());
            }
            HostKind::Relay => {
                tokio::spawn(self.clone().discover_proxies(id.to_string()));
            }
            HostKind::Ssh => {
                // Prewarm only the single session-history bulk channel in the background so the
                // first session click doesn't pay SSH channel-open + `yi-agentd bridge` startup.
                // `io_bulk` stays lazy to respect constrained sshd `MaxSessions`.
                let me = self.clone();
                let conn = c.clone();
                let expected_rpc = rpc.clone();
                tokio::spawn(async move {
                    if !expected_rpc.is_closed()
                        && conn.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, &expected_rpc))
                    {
                        let _ = me.bulk_rpc(&conn, BulkLane::Session).await;
                    }
                });
            }
            _ => {}
        }
        match self.evaluate_reconnect_upgrade(id, conn_id, config_ver, mismatch) {
            ReconnectOutcome::Done(seq) => {
                self.auto_tried.lock().unwrap().remove(id);
                self.upgrade_event(
                    id,
                    "done",
                    "Upgrade complete",
                    Some(&ErrorDetail::new("upgrade.done")),
                    None,
                    seq,
                );
            }
            ReconnectOutcome::Error(m, key, seq) => {
                self.upgrade_event(id, "error", m, Some(&ErrorDetail::new(key)), None, seq)
            }
            ReconnectOutcome::ClearWaiting(Some(seq)) => {
                self.upgrade_event(id, "cancelled", "", None, None, seq)
            }
            ReconnectOutcome::ClearWaiting(None) | ReconnectOutcome::KeepInProgress => {}
            ReconnectOutcome::KeepAndShutdownOld => {
                let old_rpc = rpc.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(3), old_rpc.call("daemon.shutdown", json!({}))).await;
                });
            }
            ReconnectOutcome::None => {
                let can_auto = mismatch
                    && config_ver == c.config_ver.load(Ordering::SeqCst)
                    && self.should_auto_upgrade(h, &hello);
                if can_auto {
                    if let Some((wait_gen, cancel_rx)) = self.arm_waiting_upgrade(id, c, conn_id, config_ver) {
                        tokio::spawn(self.clone().auto_upgrade(
                            id.to_string(),
                            conn_id,
                            config_ver,
                            wait_gen,
                            cancel_rx,
                        ));
                    } else if !self.has_newer_live_conn(c, conn_id, config_ver) {
                        self.clear_stale_waiting_upgrade(id);
                    }
                } else if !self.has_newer_live_conn(c, conn_id, config_ver) {
                    self.clear_stale_waiting_upgrade(id);
                }
            }
        }
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        let fg_now = self.lifecycle.lock().unwrap().foreground;
        if fg_now != fg {
            self.sync_rpc_lifecycle(id, c, &rpc, true).await;
        } else if fg_now {
            self.resubscribe(id, c, &rpc).await;
        }
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        Ok(AttemptOutcome::Connected(rpc, status))
    }

    /// Sync shareable hosts (and their jump hosts) and trusted host fingerprints to the local yi-agentd, so paired devices can be forwarded through this machine
    pub(super) async fn sync_proxy_hosts(self: Arc<Self>) {
        let Some(local) = self.store.lock().unwrap().hosts.iter().find(|h| h.kind == HostKind::Local).map(|h| h.id.clone()) else {
            return;
        };
        if self.conn(&local).rpc().is_none() {
            return;
        }
        let hosts = self.store.lock().unwrap().hosts.clone();
        let shared: Vec<&HostConfig> = hosts
            .iter()
            .filter(|h| h.relay_share && matches!(h.kind, HostKind::Ssh | HostKind::Relay))
            .collect();
        let jumps: HashSet<&str> = shared
            .iter()
            .filter_map(|h| h.ssh.as_ref().map(|t| t.jump_host_id.as_str()))
            .filter(|j| !j.is_empty())
            .collect();
        let send: Vec<HostConfig> = hosts
            .iter()
            .filter(|h| shared.iter().any(|s| s.id == h.id) || jumps.contains(h.id.as_str()))
            .cloned()
            .collect();
        let known = tokio::fs::read_to_string(&self.known.app_file).await.unwrap_or_default();
        let _ = self
            .rpc(&local, yi_proto::methods::PROXY_SET_HOSTS, json!({"hosts": send, "knownHosts": known}))
            .await;
    }

    /// Which hosts a relay host (computer) shares: synced as local forwarded hosts with id `<relay host id>~<host id over there>`
    async fn discover_proxies(self: Arc<Self>, via: String) {
        // Older yi-agentd has no proxy.list and doesn't support forwarding
        let Ok(list) = self.rpc(&via, yi_proto::methods::PROXY_LIST, json!({})).await else {
            return;
        };
        let via_name = self.host(&via).map(|h| h.name).unwrap_or_default();
        let items: Vec<(String, String)> = list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| Some((x["id"].as_str()?.to_string(), x["name"].as_str().unwrap_or("").to_string())))
            .collect();
        let (added, stale, changed) = {
            let mut st = self.store.lock().unwrap();
            let wanted: HashSet<String> = items.iter().map(|(t, _)| format!("{via}~{t}")).collect();
            let stale: Vec<String> = st
                .hosts
                .iter()
                .filter(|h| h.kind == HostKind::Proxy && h.via_host_id.as_deref() == Some(&via) && !wanted.contains(&h.id))
                .map(|h| h.id.clone())
                .collect();
            let mut added = vec![];
            let mut changed = !stale.is_empty();
            for id in &stale {
                st.remove(id);
            }
            for (tid, name) in &items {
                let id = format!("{via}~{tid}");
                let name = format!("{name} (via {via_name})");
                match st.get(&id) {
                    Some(old) if old.name == name => {}
                    Some(mut old) => {
                        old.name = name;
                        st.upsert(old);
                        changed = true;
                    }
                    None => {
                        st.upsert(HostConfig {
                            id: id.clone(),
                            name,
                            kind: HostKind::Proxy,
                            ssh: None,
                            pairing: None,
                            auto_connect: true,
                            install_service: false,
                            remote_os: None,
                            remote_arch: None,
                            relay_share: false,
                            via_host_id: Some(via.clone()),
                            target_id: Some(tid.clone()),
                        });
                        added.push(id);
                        changed = true;
                    }
                }
            }
            if changed {
                let _ = st.save();
            }
            (added, stale, changed)
        };
        for id in &stale {
            self.disconnect(id).await;
            self.conns.lock().unwrap().remove(id);
        }
        for id in &added {
            self.clone().ensure_loop(id, None);
        }
        if changed {
            self.emit(json!({"type": "hosts.changed"}));
        }
    }
}
