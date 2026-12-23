use super::{error_detail, ActiveUpgrade, ClientHub, HostConn, ReconnectOutcome};
use crate::deploy;
use crate::hosts::{HostConfig, HostKind};
use crate::rpc::RpcConn;
use crate::ssh::{self, SshSession};
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use yi_proto::{AppError, ErrorDetail};

impl ClientHub {
    /// Upgrade progress: phase is waiting (for turns to end) / uploading / restarting / done / error / cancelled
    pub(super) fn upgrade_event(
        &self,
        id: &str,
        phase: &str,
        message: &str,
        detail: Option<&ErrorDetail>,
        progress: Option<f64>,
        seq: u64,
    ) {
        let mut ev = json!({
            "type": "upgrade",
            "hostId": id,
            "phase": phase,
            "message": message,
            "progress": progress,
            "seq": seq,
        });
        if let Some(d) = detail {
            ev["detail"] = json!(d);
        }
        self.emit(ev);
    }

    fn format_upgrade_error(raw: &str, detail: Option<ErrorDetail>) -> (String, Option<ErrorDetail>) {
        if raw.starts_with(ssh::ERR_HOSTKEY_UNKNOWN) {
            return (
                "Remote host fingerprint is not trusted yet; confirm it on the Hosts page and retry".into(),
                Some(ErrorDetail::new("upgrade.hostKeyUnknown")),
            );
        }
        if raw.starts_with(ssh::ERR_HOSTKEY_CHANGED) {
            return (
                "Remote host fingerprint has changed; confirm it on the Hosts page and retry".into(),
                Some(ErrorDetail::new("upgrade.hostKeyChanged")),
            );
        }
        for prefix in [ssh::ERR_AUTH, ssh::ERR_KEY, "NO_YI_AGENTD_BINARY"] {
            if let Some(rest) = raw.strip_prefix(prefix).and_then(|s| s.strip_prefix(':')) {
                return (rest.trim().to_string(), detail);
            }
        }
        (raw.to_string(), detail)
    }

    fn set_upgrade_progress(
        &self,
        id: &str,
        gen: u64,
        phase: &str,
        message: &str,
        detail: Option<ErrorDetail>,
        progress: Option<f64>,
    ) -> bool {
        let seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            if !tracker.active.get(id).is_some_and(|u| u.gen == gen) {
                return false;
            }
            let seq = tracker.next_seq();
            if let Some(u) = tracker.active.get_mut(id) {
                u.seq = seq;
                u.phase = phase.to_string();
                u.message = message.to_string();
                u.detail = detail.clone();
                u.progress = progress;
            }
            seq
        };
        self.upgrade_event(id, phase, message, detail.as_ref(), progress, seq);
        true
    }

    pub(super) fn finish_upgrade_gen(
        &self,
        id: &str,
        gen: u64,
        phase: &str,
        message: &str,
        detail: Option<ErrorDetail>,
    ) -> bool {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            if tracker.active.get(id).is_some_and(|u| u.gen == gen) {
                tracker.active.remove(id);
                Some(tracker.next_seq())
            } else {
                None
            }
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, phase, message, detail.as_ref(), None, seq);
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_upgrade(&self, id: &str) {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker.active.remove(id) else {
                return;
            };
            if let Some(tx) = u.cancel {
                let _ = tx.send(true);
            }
            (u.seq > 0).then(|| tracker.next_seq())
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, "cancelled", "", None, None, seq);
        }
    }

    fn clear_waiting_upgrade_gen(&self, id: &str, wait_gen: u64) {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker.active.get(id) else {
                return;
            };
            if u.gen != wait_gen || u.in_progress {
                return;
            }
            let had_seq = u.seq > 0;
            if let Some(u) = tracker.active.remove(id) {
                if let Some(tx) = u.cancel {
                    let _ = tx.send(true);
                }
            }
            had_seq.then(|| tracker.next_seq())
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, "cancelled", "", None, None, seq);
        }
    }

    pub(super) fn active_upgrades_snapshot(&self) -> (serde_json::Map<String, Value>, u64) {
        let tracker = self.upgrading.lock().unwrap();
        let mut out = serde_json::Map::new();
        for (id, u) in &tracker.active {
            if u.seq == 0 || (u.message.is_empty() && u.phase == "uploading" && u.progress.is_none()) {
                continue;
            }
            let mut item = json!({
                "phase": u.phase,
                "message": u.message,
                "progress": u.progress,
                "seq": u.seq,
            });
            if let Some(ref d) = u.detail {
                item["detail"] = json!(d);
            }
            out.insert(id.clone(), item);
        }
        (out, tracker.next_seq)
    }

    pub(super) fn evaluate_reconnect_upgrade(&self, id: &str, conn_id: u64, config_ver: u64, mismatch: bool) -> ReconnectOutcome {
        let mut tracker = self.upgrading.lock().unwrap();
        match tracker.active.get(id) {
            Some(u) if u.restarting && conn_id > u.restart_after_conn_id && config_ver == u.target_config_ver => {
                tracker.active.remove(id);
                let seq = tracker.next_seq();
                if mismatch {
                    ReconnectOutcome::Error(
                        "Version still does not match after upgrade; retry manually on the Hosts page",
                        "upgrade.versionStillMismatch",
                        seq,
                    )
                } else {
                    ReconnectOutcome::Done(seq)
                }
            }
            Some(u) if u.restarting && conn_id <= u.restart_after_conn_id && config_ver == u.target_config_ver => {
                if !mismatch {
                    tracker.active.remove(id);
                    ReconnectOutcome::Done(tracker.next_seq())
                } else {
                    ReconnectOutcome::KeepAndShutdownOld
                }
            }
            Some(u) if u.in_progress && !mismatch && config_ver == u.target_config_ver => {
                // Another client already upgraded the daemon while we were still preparing
                tracker.active.remove(id);
                ReconnectOutcome::Done(tracker.next_seq())
            }
            Some(u) if u.in_progress => ReconnectOutcome::KeepInProgress,
            Some(u) if !u.in_progress && !mismatch => {
                let had_seq = u.seq > 0;
                if let Some(old) = tracker.active.remove(id) {
                    if let Some(tx) = old.cancel {
                        let _ = tx.send(true);
                    }
                }
                let seq = had_seq.then(|| tracker.next_seq());
                ReconnectOutcome::ClearWaiting(seq)
            }
            _ => ReconnectOutcome::None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_reconnect_failure_during_upgrade(
        &self,
        id: &str,
        conn_id: u64,
        config_ver: u64,
        msg: &str,
        detail: Option<ErrorDetail>,
        code: Option<&str>,
        is_ssh: bool,
        ssh_was_opened: bool,
    ) {
        let ev = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker
                .active
                .get_mut(id)
                .filter(|u| u.restarting && conn_id > u.restart_after_conn_id && config_ver == u.target_config_ver)
            else {
                return;
            };
            // On SSH hosts, fail immediately on any SSH connect/auth/hostkey/channel failure;
            // only tolerate brief `hello` EOF races right after SSH opened while the old daemon exits.
            let immediate = code.is_some() || (is_ssh && !ssh_was_opened);
            if !immediate {
                u.restart_fails += 1;
                if u.restart_fails < 3 {
                    return;
                }
            }
            tracker.active.remove(id);
            let seq = tracker.next_seq();
            let (clean, clean_detail) = Self::format_upgrade_error(msg, detail);
            let full_detail = ErrorDetail::new("upgrade.reconnectFailed")
                .param_cause("cause", clean_detail, clean.clone());
            (format!("Reconnect failed after upgrade: {clean}"), full_detail, seq)
        };
        self.upgrade_event(id, "error", &ev.0, Some(&ev.1), None, ev.2);
    }

    /// Local: the binary is the one shipped in the installer, so a version mismatch means restart.
    /// SSH: only upgrade when the client is newer than the daemon, so two computers on different versions don't keep overwriting each other. Relays can't transfer files, so just notify
    pub(super) fn should_auto_upgrade(&self, h: &HostConfig, hello: &Value) -> bool {
        match h.kind {
            HostKind::Local => true,
            HostKind::Ssh => hello["buildTime"].as_u64().unwrap_or(0) < yi_proto::build_time(),
            HostKind::Relay | HostKind::Proxy => false,
        }
    }

    pub(super) fn arm_waiting_upgrade(
        &self,
        id: &str,
        c: &HostConn,
        conn_id: u64,
        config_ver: u64,
    ) -> Option<(u64, tokio::sync::watch::Receiver<bool>)> {
        let mut tracker = self.upgrading.lock().unwrap();
        if self.auto_tried.lock().unwrap().contains(id) {
            return None;
        }
        if c.stop.load(Ordering::SeqCst)
            || c.config_ver.load(Ordering::SeqCst) != config_ver
            || !c.bound_rpc().is_some_and(|b| b.conn_id == conn_id && !b.rpc.is_closed())
        {
            return None;
        }
        // Never overwrite an active upload/restart (`in_progress`).
        // If a stale `waiting` entry remains from a prior connection (e.g. fast SSH reconnect
        // before the previous watcher exited), supersede it seamlessly without emitting a
        // spurious `cancelled` flash, preserving its visible state until the new poll updates it.
        let prev = match tracker.active.get(id) {
            Some(u) if u.in_progress => return None,
            Some(_) => tracker.active.remove(id),
            None => None,
        };
        let (carry_seq, carry_msg, carry_detail) = if let Some(old) = prev {
            if let Some(tx) = old.cancel {
                let _ = tx.send(true);
            }
            (old.seq, old.message, old.detail)
        } else {
            (0, String::new(), None)
        };
        let wait_gen = tracker.next_gen();
        let (tx, rx) = tokio::sync::watch::channel(false);
        tracker.active.insert(
            id.to_string(),
            ActiveUpgrade {
                gen: wait_gen,
                seq: carry_seq,
                phase: "waiting".into(),
                message: carry_msg,
                detail: carry_detail,
                progress: None,
                in_progress: false,
                restarting: false,
                restart_fails: 0,
                target_config_ver: config_ver,
                restart_after_conn_id: 0,
                cancel: Some(tx),
            },
        );
        Some((wait_gen, rx))
    }

    pub(super) fn has_newer_live_conn(&self, c: &HostConn, conn_id: u64, config_ver: u64) -> bool {
        !c.stop.load(Ordering::SeqCst)
            && c.config_ver.load(Ordering::SeqCst) == config_ver
            && c.bound_rpc()
                .is_some_and(|b| b.conn_id > conn_id && b.config_ver == config_ver && !b.rpc.is_closed())
    }

    pub(super) fn clear_stale_waiting_upgrade(&self, id: &str) {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker.active.get(id) else {
                return;
            };
            if u.in_progress {
                return;
            }
            let had_seq = u.seq > 0;
            if let Some(old) = tracker.active.remove(id) {
                if let Some(tx) = old.cancel {
                    let _ = tx.send(true);
                }
            }
            had_seq.then(|| tracker.next_seq())
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, "cancelled", "", None, None, seq);
        }
    }

    /// Auto-upgrade: if turns are running, wait for them to finish (usable as normal meanwhile), then upgrade
    pub(super) async fn auto_upgrade(
        self: Arc<Self>,
        id: String,
        conn_id: u64,
        config_ver: u64,
        wait_gen: u64,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let c = self.conn(&id);
        let still_valid = |cancelled: bool| -> Option<Arc<RpcConn>> {
            if cancelled || c.stop.load(Ordering::SeqCst) || c.config_ver.load(Ordering::SeqCst) != config_ver {
                return None;
            }
            let bound = c.bound_rpc()?;
            if bound.conn_id != conn_id || bound.rpc.is_closed() {
                return None;
            }
            let st = c.status.lock().unwrap().clone();
            if st["status"] != "connected" || st["versionMismatch"] != json!(true) {
                return None;
            }
            if !self
                .upgrading
                .lock()
                .unwrap()
                .active
                .get(&id)
                .is_some_and(|u| u.gen == wait_gen)
            {
                return None;
            }
            Some(bound.rpc)
        };

        // Copy the bool inside a tiny scope so the `watch::Ref` read-lock guard is always
        // dropped before any subsequent `clear_waiting_upgrade_gen` -> `tx.send(true)` write lock.
        let is_cancelled = |rx: &tokio::sync::watch::Receiver<bool>| -> bool { *rx.borrow() };

        let exit_waiting = |cancelled: bool| {
            // If a newer live connection has already replaced `c.rpc` (e.g. fast reconnect
            // inside `finish_attempt` between `c.rpc.replace(...)` and `arm_waiting_upgrade`),
            // let that connection's `finish_attempt` supersede or clear the waiting state
            // rather than racing ahead and emitting a spurious `cancelled` flash.
            if cancelled || !self.has_newer_live_conn(&c, conn_id, config_ver) {
                self.clear_waiting_upgrade_gen(&id, wait_gen);
            }
        };

        loop {
            let Some(rpc) = still_valid(is_cancelled(&cancel_rx)) else {
                exit_waiting(is_cancelled(&cancel_rx));
                return;
            };
            let busy_res = tokio::select! {
                _ = wait_cancelled(&mut cancel_rx) => {
                    exit_waiting(true);
                    return;
                }
                r = rpc.call("session.list", json!({})) => r,
            };
            let busy = match busy_res {
                Ok(v) => v
                    .as_array()
                    .map(|a| a.iter().filter(|s| matches!(s["status"].as_str(), Some("running" | "waiting-permission"))).count())
                    .unwrap_or(0),
                Err(_) => {
                    if still_valid(is_cancelled(&cancel_rx)).is_none() {
                        exit_waiting(is_cancelled(&cancel_rx));
                        return;
                    }
                    tokio::select! {
                        _ = wait_cancelled(&mut cancel_rx) => {
                            exit_waiting(true);
                            return;
                        }
                        _ = rpc.wait_closed() => {
                            exit_waiting(is_cancelled(&cancel_rx));
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                    }
                }
            };
            if still_valid(is_cancelled(&cancel_rx)).is_none() {
                exit_waiting(is_cancelled(&cancel_rx));
                return;
            }
            if busy == 0 {
                break;
            }
            let msg = format!("{busy} active session(s) running; will upgrade yi-agentd automatically once finished");
            let detail = ErrorDetail::new("upgrade.waitingBusy").param("count", busy);
            if !self.set_upgrade_progress(&id, wait_gen, "waiting", &msg, Some(detail), None) {
                return;
            }
            tokio::select! {
                _ = wait_cancelled(&mut cancel_rx) => {
                    exit_waiting(true);
                    return;
                }
                _ = rpc.wait_closed() => {
                    exit_waiting(is_cancelled(&cancel_rx));
                    return;
                }
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
        }
        let _ = self.upgrade_inner(&id, Some(wait_gen), Some(config_ver)).await;
        exit_waiting(is_cancelled(&cancel_rx));
    }

    /// Swap in the new yi-agentd and make the old process exit; bridge / the system service restart it with the new binary, and attempt confirms the version after reconnecting
    pub(super) async fn upgrade(self: &Arc<Self>, id: &str) -> Result<()> {
        self.upgrade_inner(id, None, None).await
    }

    pub(super) async fn upgrade_inner(
        self: &Arc<Self>,
        id: &str,
        expected_wait_gen: Option<u64>,
        expected_config_ver: Option<u64>,
    ) -> Result<()> {
        let c = self.conn(id);
        let cur_ver = c.config_ver.load(Ordering::SeqCst);
        if expected_config_ver.is_some_and(|v| v != cur_ver) {
            return Ok(());
        }
        if expected_wait_gen.is_some() && c.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let h = self.host(id)?;
        if matches!(h.kind, HostKind::Relay | HostKind::Proxy) {
            return Err(AppError::unsupported(
                "upgrade.relayUnsupported",
                "Relay-connected hosts cannot be upgraded remotely; update Yi Console on that machine",
            )
            .into());
        }
        if let Some(bound) = c.bound_rpc().filter(|b| b.config_ver != cur_ver) {
            bound.rpc.close();
            c.stop.store(false, Ordering::SeqCst);
            if c.running.load(Ordering::SeqCst) {
                c.kick.notify_waiters();
            } else {
                self.clone().ensure_loop(id, None);
            }
            return Err(AppError::busy(
                "upgrade.configChangedWaitReconnect",
                "Host configuration changed and is reconnecting; wait until connected before upgrading",
            )
            .into());
        }
        let (gen, mut cancel_rx) = {
            let mut tracker = self.upgrading.lock().unwrap();
            if let Some(wg) = expected_wait_gen {
                if !tracker.active.get(id).is_some_and(|u| u.gen == wg && !u.in_progress) {
                    return Ok(());
                }
                if let Some(old) = tracker.active.remove(id) {
                    if let Some(tx) = old.cancel {
                        let _ = tx.send(true);
                    }
                }
            } else if let Some(prev) = tracker.active.get(id) {
                if prev.in_progress {
                    return Ok(());
                }
                if let Some(old) = tracker.active.remove(id) {
                    if let Some(tx) = old.cancel {
                        let _ = tx.send(true);
                    }
                }
            }
            let gen = tracker.next_gen();
            let (tx, rx) = tokio::sync::watch::channel(false);
            tracker.active.insert(
                id.to_string(),
                ActiveUpgrade {
                    gen,
                    seq: 0,
                    phase: "uploading".into(),
                    message: String::new(),
                    detail: None,
                    progress: None,
                    in_progress: true,
                    restarting: false,
                    restart_fails: 0,
                    target_config_ver: cur_ver,
                    restart_after_conn_id: 0,
                    cancel: Some(tx),
                },
            );
            // Record the host as tried only once an actual upgrade starts (not while merely waiting
            // for busy sessions), so transient disconnects during `waiting` can re-arm cleanly while
            // failed upload/restart attempts never retry in an infinite loop.
            self.auto_tried.lock().unwrap().insert(id.to_string());
            (gen, rx)
        };

        enum UpgradeStep {
            Ok(Option<(Arc<SshSession>, deploy::Platform, deploy::StagedUpload)>),
            Cancelled,
            Err(anyhow::Error),
        }

        let (upgrade_ssh_guard, upgrade_ssh_slot) = CloseSshOnDrop::new();

        let stage_work = async {
            if h.kind == HostKind::Local {
                // Already synced on connect; confirm once more here
                self.set_upgrade_progress(
                    id,
                    gen,
                    "uploading",
                    "Preparing new yi-agentd...",
                    Some(ErrorDetail::new("upgrade.preparing")),
                    Some(1.0),
                );
                self.local_yi_agentd_async().await?;
                return anyhow::Ok(None);
            }
            if h.kind == HostKind::Ssh {
                self.set_upgrade_progress(
                    id,
                    gen,
                    "uploading",
                    "Detecting remote platform...",
                    Some(ErrorDetail::new("upgrade.detectingPlatform")),
                    Some(0.0),
                );
                // Always open a dedicated SSH session for upgrades so SFTP traffic never contends with live RPC/bulk channels or hangs on a wedged main connection.
                let s = self.ssh_session(&h).await?;
                *upgrade_ssh_slot.lock().unwrap() = Some(s.clone());
                let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                let bin = deploy::local_binary(self.yi_agentd_dir.as_deref(), &p.os, &p.arch).ok_or_else(|| {
                    AppError::unsupported(
                        "upgrade.missingBundledBinary",
                        format!("Client does not bundle yi-agentd-{}-{}", p.os, p.arch),
                    )
                    .param("os", p.os.clone())
                    .param("arch", p.arch.clone())
                })?;
                let me = self.clone();
                let hid = id.to_string();
                let last = std::sync::atomic::AtomicU64::new(0);
                let last_total = std::sync::atomic::AtomicU64::new(0);
                let staged = deploy::stage_upload(&s, &p, &bin, move |sent: u64, total: u64| {
                    // Report every 5% to avoid flooding, and immediately reset when a fallback upload starts.
                    if should_report_upload_progress(&last, &last_total, sent, total) {
                        let sent_mb = format!("{:.1}", sent as f64 / 1048576.0);
                        let total_mb = format!("{:.1}", total as f64 / 1048576.0);
                        me.set_upgrade_progress(
                            &hid,
                            gen,
                            "uploading",
                            &format!("Uploading new yi-agentd ({sent_mb} / {total_mb} MB)"),
                            Some(
                                ErrorDetail::new("upgrade.uploading")
                                    .param("sentMb", sent_mb)
                                    .param("totalMb", total_mb),
                            ),
                            Some(sent as f64 / total.max(1) as f64),
                        );
                    }
                })
                .await?;
                return anyhow::Ok(Some((s, p, staged)));
            }
            anyhow::Ok(None)
        };

        let step = tokio::select! {
            _ = wait_cancelled(&mut cancel_rx) => UpgradeStep::Cancelled,
            res = stage_work => match res {
                Ok(v) => UpgradeStep::Ok(v),
                Err(e) => UpgradeStep::Err(e),
            },
        };

        let staged = match step {
            UpgradeStep::Cancelled => return Ok(()),
            UpgradeStep::Err(e) => {
                let (clean, clean_detail) = Self::format_upgrade_error(&format!("{e:#}"), error_detail(&e));
                let full_detail = ErrorDetail::new("upgrade.failed")
                    .param_cause("cause", clean_detail, clean.clone());
                self.finish_upgrade_gen(id, gen, "error", &format!("Upgrade failed: {clean}"), Some(full_detail));
                return Err(e);
            }
            UpgradeStep::Ok(v) => v,
        };

        let can_commit = !*cancel_rx.borrow_and_update()
            && c.config_ver.load(Ordering::SeqCst) == cur_ver
            && self
                .upgrading
                .lock()
                .unwrap()
                .active
                .get(id)
                .is_some_and(|u| u.gen == gen);
        if !can_commit {
            return Ok(());
        }

        // Non-cancellable commit phase: swap `.new` into target cleanly before triggering restart.
        // Keep the dedicated SSH session and Platform alive until after restart so we can fall back to `yi-agentd stop` if the main RPC is missing or stalled.
        let ssh_restart = if let Some((commit_sess, platform, staged)) = staged {
            if let Err(e) = deploy::commit_upload(&commit_sess, staged).await {
                let (clean, clean_detail) = Self::format_upgrade_error(&format!("{e:#}"), error_detail(&e));
                let full_detail = ErrorDetail::new("upgrade.failed")
                    .param_cause("cause", clean_detail, clean.clone());
                self.finish_upgrade_gen(id, gen, "error", &format!("Upgrade failed: {clean}"), Some(full_detail));
                return Err(e);
            }
            Some((commit_sess, platform))
        } else {
            None
        };

        let restart_detail = ErrorDetail::new("upgrade.restarting");
        let restart_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            if *cancel_rx.borrow_and_update() || c.config_ver.load(Ordering::SeqCst) != cur_ver {
                return Ok(());
            }
            if !tracker.active.get(id).is_some_and(|u| u.gen == gen) {
                return Ok(());
            }
            let seq = tracker.next_seq();
            let after_conn_id = self.conn_seq.load(Ordering::SeqCst);
            if let Some(u) = tracker.active.get_mut(id) {
                u.seq = seq;
                u.phase = "restarting".into();
                u.message = "Restarting daemon...".into();
                u.detail = Some(restart_detail.clone());
                u.progress = None;
                u.restarting = true;
                u.restart_fails = 0;
                u.restart_after_conn_id = after_conn_id;
            }
            seq
        };
        self.upgrade_event(id, "restarting", "Restarting daemon...", Some(&restart_detail), None, restart_seq);

        self.request_daemon_restart(id, &c, cur_ver, ssh_restart.as_ref())
            .await;
        drop(ssh_restart);
        drop(upgrade_ssh_guard);

        // Reconnect timeout fallback: report an error if not reconnected within a minute, so the UI isn't blocked forever
        let me = self.clone();
        let hid = id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            me.finish_upgrade_gen(
                &hid,
                gen,
                "error",
                "Daemon did not reconnect within 1 minute; check the host status",
                Some(ErrorDetail::new("upgrade.reconnectTimeout")),
            );
        });
        Ok(())
    }

    pub(super) async fn request_daemon_restart(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        cur_ver: u64,
        ssh_restart: Option<&(Arc<SshSession>, deploy::Platform)>,
    ) {
        let mut stopped_via_rpc = false;
        let stale_or_failed_bound = match c.bound_rpc() {
            Some(bound) if bound.config_ver == cur_ver => {
                let shutdown_res = tokio::time::timeout(
                    Duration::from_secs(3),
                    bound.rpc.call("daemon.shutdown", json!({})),
                )
                .await;
                if matches!(shutdown_res, Ok(Ok(_))) {
                    stopped_via_rpc = true;
                    None
                } else {
                    Some(bound)
                }
            }
            other => other,
        };
        if !stopped_via_rpc {
            if let Some((sess, platform)) = ssh_restart {
                let _ = sess
                    .exec_timeout(&platform.command("stop"), Duration::from_secs(10))
                    .await;
            }
            if let Some(bound) = stale_or_failed_bound {
                bound.rpc.close();
            }
            c.stop.store(false, Ordering::SeqCst);
            if c.running.load(Ordering::SeqCst) {
                c.kick.notify_waiters();
            } else {
                self.clone().ensure_loop(id, None);
            }
        }
        if !c.running.load(Ordering::SeqCst) {
            c.stop.store(false, Ordering::SeqCst);
            self.clone().ensure_loop(id, None);
        }
    }
}

/// Closes a dedicated SSH session when dropped (even if the owning future is cancelled externally).
struct CloseSshOnDrop {
    slot: Arc<Mutex<Option<Arc<SshSession>>>>,
}

impl CloseSshOnDrop {
    fn new() -> (Self, Arc<Mutex<Option<Arc<SshSession>>>>) {
        let slot = Arc::new(Mutex::new(None));
        (Self { slot: slot.clone() }, slot)
    }
}

impl Drop for CloseSshOnDrop {
    fn drop(&mut self) {
        if let Some(s) = self.slot.lock().unwrap().take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    s.close().await;
                });
            }
        }
    }
}

/// Wait until the cancellation watch becomes `true` (ignoring sender drops when `false`).
async fn wait_cancelled(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            if *rx.borrow_and_update() {
                return;
            }
            std::future::pending::<()>().await;
        }
    }
}

pub(super) fn should_report_upload_progress(
    last_pct: &std::sync::atomic::AtomicU64,
    last_total: &std::sync::atomic::AtomicU64,
    sent: u64,
    total: u64,
) -> bool {
    let pct = sent * 100 / total.max(1);
    let prev_pct = last_pct.load(Ordering::Relaxed);
    let prev_total = last_total.load(Ordering::Relaxed);
    if prev_total != total || pct < prev_pct || pct >= prev_pct + 5 || sent == total {
        last_total.store(total, Ordering::Relaxed);
        last_pct.store(pct, Ordering::Relaxed);
        true
    } else {
        false
    }
}
