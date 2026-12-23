use super::*;

impl Hub {
    // ---- Automatic continue after a usage limit (chat mode; the adapter reports `RateLimit { phase: "hit" }` before TurnEnd) ----

    /// The tool's turn failed on the usage limit
    pub(super) fn limit_hit(self: &Arc<Self>, sid: &str, gen: u64, resets_at: Option<i64>, limit: Option<String>) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        rt.turn.lock().unwrap().limited = true;
        let (agent_id, mode, account_id) = {
            let mut i = rt.info.lock().unwrap();
            i.limit_hits += 1;
            (i.agent_id(), i.mode, i.account_id.clone())
        };
        if let (Some(ref agent_id), Some(aid)) = (&agent_id, &account_id) {
            self.accounts.set_runtime_state(
                agent_id,
                aid,
                AccountState::Limited,
                limit.clone().or_else(|| Some("rate_limit".into())),
            );
            {
                let mut turn_rt = rt.turn.lock().unwrap();
                if !turn_rt.failover_tried.iter().any(|x| x == aid) {
                    turn_rt.failover_tried.push(aid.clone());
                }
            }
            self.publish_accounts_updated(agent_id, None);
        }
        if mode == SessionMode::Structured {
            if let Some(ref agent_id) = agent_id.filter(|a| self.accounts.supports_accounts(a)) {
                let mut tried = rt.turn.lock().unwrap().failover_tried.clone();
                loop {
                    let Some(cand) = self
                        .accounts
                        .next_failover_candidate(agent_id, account_id.as_deref(), &tried)
                    else {
                        break;
                    };
                    if self.accounts.effective_isolation(agent_id, cand.auth_kind)
                        == AccountIsolation::HostActive
                        && self.has_busy_other_host_session(agent_id, sid)
                    {
                        tried.push(cand.id.clone());
                        continue;
                    }
                    let mut turn_rt = rt.turn.lock().unwrap();
                    turn_rt.failover_tried.push(cand.id.clone());
                    turn_rt.pending_failover = Some((cand.id, resets_at, limit));
                    return;
                }
            }
        }
        self.fallback_plan_resume(sid, resets_at, limit);
    }

    pub(super) fn fallback_plan_resume(self: &Arc<Self>, sid: &str, resets_at: Option<i64>, limit: Option<String>) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let (agent_id, account_id) = {
            let i = rt.info.lock().unwrap();
            (i.agent_id(), i.account_id.clone())
        };
        if let Some(r) = resets_at {
            return self.plan_resume(sid, r, limit, false, None);
        }
        let Some(agent_id) = agent_id else {
            return self.emit(sid, 0, limit_event("skipped", None, limit, None, Some("unknown")));
        };
        // The agent didn't say when it resets: ask the quota probe for the exhausted window.
        // Capture `(resume_token, account_id)` before spawning so clear/rewind/manual-send/account-switch
        // while the probe is in flight prevents arming a stale auto-resume.
        let expected_token = {
            let mut turn_rt = rt.turn.lock().unwrap();
            turn_rt.limit_probing = true;
            turn_rt.resume_token
        };
        let hub = self.clone();
        let sid = sid.to_string();
        tokio::spawn(async move {
            let settings = hub.settings.read().unwrap().clone();
            let reset = match hub.agents.resolve(&agent_id, &settings) {
                Some(agent) => crate::probe::quota_for_agent(
                    &hub,
                    agent,
                    &settings,
                    account_id.as_deref(),
                    true,
                )
                .await
                .ok()
                .and_then(|q| exhausted_reset(&q, now_ms())),
                None => None,
            };
            let token_matches = {
                let mut turn_rt = rt.turn.lock().unwrap();
                let same = turn_rt.resume_token == expected_token;
                if same {
                    turn_rt.limit_probing = false;
                }
                same
            };
            if rt.deleted.load(Ordering::Acquire) || !token_matches {
                return;
            }
            if rt.info.lock().unwrap().account_id != account_id {
                return;
            }
            match reset {
                Some(r) => hub.plan_resume(&sid, r, limit, true, Some((expected_token, account_id))),
                None => hub.emit(&sid, 0, limit_event("skipped", None, limit, None, Some("unknown"))),
            }
        });
    }

    fn auto_resume_max_hits(&self) -> u32 {
        self.settings
            .read()
            .unwrap()
            .auto_resume_max_hits
            .unwrap_or(MAX_AUTO_RESUMES)
    }

    pub(super) fn clear_auto_resume_paused(&self, sid: &str) -> bool {
        let Ok(rt) = self.get(sid) else {
            return false;
        };
        self.persist_info_best_effort(&rt, |i| i.auto_resume_paused.take().is_some())
            .is_some()
    }

    /// Clear any paused auto-resume banner and, if the session was paused or tripped past the threshold,
    /// reset `limit_hits` so future quota hits can schedule auto-resume again.
    pub(super) fn clear_auto_resume_paused_and_tripped(&self, sid: &str) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let max_hits = self.auto_resume_max_hits();
        self.persist_info_best_effort(&rt, |i| {
            let had_paused = i.auto_resume_paused.take().is_some();
            let tripped = max_hits > 0 && i.limit_hits > max_hits;
            if (had_paused || tripped) && i.limit_hits > 0 {
                i.limit_hits = 0;
                return true;
            }
            had_paused
        });
    }

    /// Decide whether to continue automatically and arm the timer. `late`: decided after the turn already ended (via the probe),
    /// so if the user has carried on meanwhile, leave it alone. When `expected` is provided, verify both `resume_token`
    /// and `account_id` still match before arming.
    pub(super) fn plan_resume(
        self: &Arc<Self>,
        sid: &str,
        resets_at: i64,
        limit: Option<String>,
        late: bool,
        expected: Option<(u64, Option<String>)>,
    ) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let (enabled, max_hits) = {
            let s = self.settings.read().unwrap();
            (
                s.auto_resume.unwrap_or(true),
                s.auto_resume_max_hits.unwrap_or(MAX_AUTO_RESUMES),
            )
        };
        let decision = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return;
            }
            if let Some((expected_token, ref expected_account)) = expected {
                if rt.turn.lock().unwrap().resume_token != expected_token {
                    return;
                }
                if rt.info.lock().unwrap().account_id != *expected_account {
                    return;
                }
            }
            let (info, decision, changed) = {
                let mut i = rt.info.lock().unwrap();
                if i.mode != SessionMode::Structured
                    || late && matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                {
                    return;
                }
                let d = resume_decision(enabled, resets_at, i.limit_hits, max_hits, now_ms());
                let changed = match d {
                    Ok(at) => {
                        i.auto_resume = Some(AutoResume {
                            at,
                            resets_at,
                            limit: limit.clone(),
                        });
                        i.auto_resume_paused = None;
                        true
                    }
                    Err("repeated") => {
                        i.auto_resume = None;
                        i.auto_resume_paused = Some(AutoResumePaused {
                            resets_at: Some(resets_at),
                            limit: limit.clone(),
                            reason: "repeated".into(),
                            hits: i.limit_hits,
                        });
                        true
                    }
                    Err(_) => i.auto_resume_paused.take().is_some(),
                };
                (i.clone(), d, changed)
            };
            if changed {
                let _ = self.store.save_session(&info);
                self.broadcast_updated(&info);
            }
            decision
        };
        match decision {
            Ok(at) => {
                self.emit(sid, 0, limit_event("scheduled", Some(resets_at), limit, Some(at), None));
                self.arm_resume(sid);
            }
            Err(why) => self.emit(sid, 0, limit_event("skipped", Some(resets_at), limit, None, Some(why))),
        }
    }

    /// Start the timer for the session's pending automatic continue. Sleeps in short steps against the wall clock,
    /// because the monotonic clock stops while the computer is suspended
    fn arm_resume(self: &Arc<Self>, sid: &str) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let Some(at) = rt.info.lock().unwrap().auto_resume.as_ref().map(|a| a.at) else {
            return;
        };
        let token = {
            let mut turn_rt = rt.turn.lock().unwrap();
            turn_rt.resume_token += 1;
            turn_rt.resume_token
        };
        let hub = self.clone();
        let sid = sid.to_string();
        tokio::spawn(async move {
            loop {
                let left = at - now_ms();
                if left <= 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(left.min(30_000) as u64)).await;
                if rt.turn.lock().unwrap().resume_token != token {
                    return;
                }
            }
            if let Err(e) = hub.fire_resume(&sid, Some(token), "auto") {
                let detail = ErrorDetail::new("limit.autoContinueFailed")
                    .param_cause("cause", error_detail_of(&e), e.to_string());
                hub.emit(&sid, 0, EventBody::error_coded(detail, format!("Auto-continue failed: {e}")));
            }
        });
    }

    /// Re-arm pending automatic continues after a daemon restart (ones already due fire right away)
    pub fn arm_pending_resumes(self: &Arc<Self>) {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                i.auto_resume.is_some().then(|| i.id.clone())
            })
            .collect();
        for id in ids {
            self.arm_resume(&id);
        }
    }

    /// Send the continue message. `token` is the timer's (`None`: the user clicked "Continue now")
    pub(super) fn fire_resume(self: &Arc<Self>, sid: &str, token: Option<u64>, reason: &str) -> Result<()> {
        let rt = self.get(sid)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        enum Trigger {
            Active(AutoResume),
            Paused(AutoResumePaused),
        }
        let (info, trigger) = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            {
                let mut turn_rt = rt.turn.lock().unwrap();
                if token.is_some_and(|tk| tk != turn_rt.resume_token) {
                    return Ok(());
                }
                turn_rt.resume_token += 1;
            }
            let (info, trigger) = {
                let mut i = rt.info.lock().unwrap();
                if let Some(p) = i.auto_resume.take() {
                    if token.is_none() {
                        i.auto_resume_paused = None;
                    }
                    (i.clone(), Some(Trigger::Active(p)))
                } else if token.is_none() {
                    if let Some(p) = i.auto_resume_paused.take() {
                        i.limit_hits = 0;
                        (i.clone(), Some(Trigger::Paused(p)))
                    } else {
                        (i.clone(), None)
                    }
                } else {
                    (i.clone(), None)
                }
            };
            let Some(trigger) = trigger else {
                if token.is_some() {
                    return Ok(());
                }
                return Err(AppError::i18n("limit.notWaitingReset", "This session is not waiting for a quota reset").into());
            };
            let _ = self.store.save_session(&info);
            self.broadcast_updated(&info);
            (info, trigger)
        };
        let (resets_at, limit) = match trigger {
            Trigger::Active(p) => (Some(p.resets_at), p.limit),
            Trigger::Paused(p) => (p.resets_at, p.limit),
        };
        let cancel = |why: &str| {
            self.emit(sid, 0, limit_event("cancelled", resets_at, limit.clone(), None, Some(why)));
        };
        if token.is_some() && !self.settings.read().unwrap().auto_resume.unwrap_or(true) {
            cancel("off");
            return Ok(());
        }
        if matches!(
            info.status,
            SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
        ) || rt.busy_transition_error().is_some()
        {
            cancel("busy");
            return Ok(());
        }
        self.emit(sid, 0, limit_event("resumed", resets_at, limit, None, Some(reason)));
        let text = self.continue_text(&info);
        self.send_with_delivery_locked(&rt, &text, vec![], vec![], true, SendDelivery::Queue, None, vec![], false)
    }

    /// Drop the pending automatic continue (and invalidate any in-flight quota probe); returns whether one was armed
    pub fn cancel_resume(&self, sid: &str, reason: &str) -> bool {
        let Ok(rt) = self.get(sid) else {
            return false;
        };
        let pending = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return false;
            }
            // Unconditionally clear `limit_probing` and bump `resume_token` under `persist_lock`
            // even when `auto_resume` is not yet armed, closing the TOCTOU window where an async
            // quota probe clears `limit_probing` before entering `plan_resume`.
            {
                let mut turn_rt = rt.turn.lock().unwrap();
                turn_rt.limit_probing = false;
                turn_rt.resume_token = turn_rt.resume_token.wrapping_add(1);
            }
            let (info, pending) = {
                let mut i = rt.info.lock().unwrap();
                let Some(p) = i.auto_resume.take() else {
                    return false;
                };
                (i.clone(), p)
            };
            let _ = self.store.save_session(&info);
            self.broadcast_updated(&info);
            pending
        };
        self.emit(sid, 0, limit_event("cancelled", Some(pending.resets_at), pending.limit, None, Some(reason)));
        true
    }

    /// Restore automatic continue after a repeated-limit pause or manual user cancellation.
    fn restore_resume(self: &Arc<Self>, sid: &str) -> Result<()> {
        let rt = self.get(sid)?;
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        if !self.settings.read().unwrap().auto_resume.unwrap_or(true) {
            return Err(AppError::unsupported(
                "limit.autoContinueDisabled",
                "Auto-continue is disabled in settings; enable it in host settings first",
            )
            .into());
        }
        enum RestoreOutcome {
            AlreadyScheduled,
            Scheduled {
                at: i64,
                resets_at: i64,
                limit: Option<String>,
            },
            SendNow {
                info: SessionInfo,
                resets_at: i64,
                limit: Option<String>,
            },
            Probe {
                limit: Option<String>,
            },
        }
        let outcome = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let cur = rt.info.lock().unwrap().clone();
            if !cur.tool.has_process() || cur.mode != SessionMode::Structured {
                return Err(AppError::unsupported("limit.chatModeOnly", "Auto-resume is only supported in chat mode").into());
            }
            if matches!(
                cur.status,
                SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
            ) {
                return Err(AppError::busy("session.running", "Session is currently running").into());
            }
            if cur.auto_resume.is_some() {
                RestoreOutcome::AlreadyScheduled
            } else {
                let (resets_at, limit) = if let Some(p) = cur.auto_resume_paused.clone() {
                    (p.resets_at, p.limit)
                } else if let Some((r, l, _)) = self.store.last_recoverable_rate_limit(sid)? {
                    (r, l)
                } else {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "limit.noRecoverableResume",
                        "No recoverable auto-resume found for this session",
                    )
                    .into());
                };
                let now = now_ms();
                if let Some(r) = resets_at {
                    if r - now > AUTO_RESUME_HORIZON_MS {
                        return Err(AppError::unsupported(
                            "limit.resetTooFar",
                            "Quota reset time is more than a day away; cannot enable auto-continue",
                        )
                        .into());
                    }
                    let at = r.max(now) + AUTO_RESUME_DELAY_MS;
                    if now >= r + AUTO_RESUME_DELAY_MS {
                        rt.turn.lock().unwrap().resume_token += 1;
                        let info = {
                            let mut i = rt.info.lock().unwrap();
                            i.limit_hits = 0;
                            i.auto_resume_paused = None;
                            i.clone()
                        };
                        self.store.save_session(&info)?;
                        self.broadcast_updated(&info);
                        RestoreOutcome::SendNow {
                            info,
                            resets_at: r,
                            limit,
                        }
                    } else {
                        let info = {
                            let mut i = rt.info.lock().unwrap();
                            i.limit_hits = 0;
                            i.auto_resume_paused = None;
                            i.auto_resume = Some(AutoResume {
                                at,
                                resets_at: r,
                                limit: limit.clone(),
                            });
                            i.clone()
                        };
                        self.store.save_session(&info)?;
                        self.broadcast_updated(&info);
                        RestoreOutcome::Scheduled {
                            at,
                            resets_at: r,
                            limit,
                        }
                    }
                } else {
                    let info = {
                        let mut i = rt.info.lock().unwrap();
                        i.limit_hits = 0;
                        i.auto_resume_paused = None;
                        i.clone()
                    };
                    self.store.save_session(&info)?;
                    self.broadcast_updated(&info);
                    RestoreOutcome::Probe { limit }
                }
            }
        };
        match outcome {
            RestoreOutcome::AlreadyScheduled => Ok(()),
            RestoreOutcome::Scheduled {
                at,
                resets_at,
                limit,
            } => {
                self.emit(
                    sid,
                    0,
                    limit_event("scheduled", Some(resets_at), limit, Some(at), Some("restored")),
                );
                self.arm_resume(sid);
                Ok(())
            }
            RestoreOutcome::SendNow {
                info,
                resets_at,
                limit,
            } => {
                self.emit(
                    sid,
                    0,
                    limit_event("resumed", Some(resets_at), limit, None, Some("restored")),
                );
                self.send_with_delivery(
                    sid,
                    &self.continue_text(&info),
                    vec![],
                    true,
                    SendDelivery::Queue,
                    None,
                    vec![],
                    false,
                )
            }
            RestoreOutcome::Probe { limit } => {
                self.fallback_plan_resume(sid, None, limit);
                Ok(())
            }
        }
    }

    fn dismiss_paused_resume(&self, sid: &str) -> Result<()> {
        let _ = self.get(sid)?;
        self.clear_auto_resume_paused(sid);
        Ok(())
    }

    /// `session.autoResume`: cancel / now / restore / dismiss
    pub fn auto_resume_action(self: &Arc<Self>, sid: &str, action: &str) -> Result<()> {
        match action {
            "cancel" => {
                if !self.cancel_resume(sid, "user") {
                    return Err(AppError::i18n("limit.notWaitingReset", "This session is not waiting for a quota reset").into());
                }
                Ok(())
            }
            "now" => self.fire_resume(sid, None, "now"),
            "restore" => self.restore_resume(sid),
            "dismiss" => self.dismiss_paused_resume(sid),
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.unknownAction",
                format!("Unknown action: {action}"),
            )
            .param("action", action)
            .into()),
        }
    }

    pub fn has_running_host_session(&self, agent: &AgentId) -> bool {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            if self.running_tx(&rt).is_none() {
                continue;
            }
            let info = rt.info.lock().unwrap().clone();
            if info.agent_id().as_ref() != Some(agent) || !self.session_uses_host_isolation(&info) {
                continue;
            }
            if info.mode == SessionMode::Terminal
                || matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting)
                || !info.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
            {
                return true;
            }
        }
        false
    }

    fn has_busy_other_host_session(&self, agent: &AgentId, exclude_sid: &str) -> bool {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            let info = rt.info.lock().unwrap().clone();
            if info.agent_id().as_ref() != Some(agent) || info.id == exclude_sid || self.running_tx(&rt).is_none() {
                continue;
            }
            if !self.session_uses_host_isolation(&info) {
                continue;
            }
            if info.mode == SessionMode::Terminal
                || matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting)
                || !info.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
            {
                return true;
            }
        }
        false
    }

    fn session_uses_host_isolation(&self, info: &SessionInfo) -> bool {
        let Some(agent_id) = info.agent_id() else {
            return false;
        };
        match info.account_id.as_deref() {
            Some(aid) => self
                .accounts
                .get_stored(&agent_id, aid)
                .is_some_and(|a| self.accounts.effective_isolation(&agent_id, a.auth_kind) == AccountIsolation::HostActive),
            None => self.accounts.driver_capabilities(&agent_id).oauth_isolation == AccountIsolation::HostActive,
        }
    }

    pub fn account_in_use_counts(&self) -> HashMap<(AgentId, String), usize> {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let mut counts = HashMap::new();
        for rt in list {
            let live = self.running_tx(&rt).is_some();
            let i = rt.info.lock().unwrap();
            if !live && !matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting) {
                continue;
            }
            if let (Some(agent_id), Some(aid)) = (i.agent_id(), &i.account_id) {
                *counts.entry((agent_id, aid.clone())).or_insert(0) += 1;
            }
        }
        counts
    }

    pub fn publish_accounts_updated(&self, agent: &AgentId, active_account_id: Option<String>) {
        if self.agents.builtin(agent).is_some_and(|a| a.provider_auth().is_some()) {
            crate::probe::clear_agent_cache(agent);
        }
        let active = active_account_id.or_else(|| self.accounts.active_account_id(agent));
        self.publish(
            None,
            methods::EV_ACCOUNTS_UPDATED,
            json!({
                "agent": agent.as_str(),
                "tool": agent.to_legacy_pair().0,
                "activeAccountId": active,
            }),
        );
    }

    pub fn on_account_deleted(&self, agent: &AgentId, account_id: &str) {
        let next_active = if self.accounts.driver_capabilities(agent).oauth_isolation == AccountIsolation::HostActive {
            self.accounts
                .active_account_id(agent)
                .and_then(|aid| self.accounts.get_stored(agent, &aid))
        } else {
            None
        };
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            let matches_deleted = {
                let i = rt.info.lock().unwrap();
                i.agent_id().as_ref() == Some(agent) && i.account_id.as_deref() == Some(account_id)
            };
            if !matches_deleted {
                continue;
            }
            if let Some(acc) = &next_active {
                self.apply_account_switch(&rt, acc, "account_deleted", true, true);
            } else {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if rt.deleted.load(Ordering::Acquire) {
                    continue;
                }
                let (sid, is_term, busy) = {
                    let i = rt.info.lock().unwrap();
                    if i.account_id.as_deref() != Some(account_id) {
                        continue;
                    }
                    (
                        i.id.clone(),
                        i.mode == SessionMode::Terminal,
                        i.mode == SessionMode::Structured
                            && (matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                                || (i.status == SessionStatus::Starting
                                    && i.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                                || !i.background_tasks.is_empty()
                                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)),
                    )
                };
                if !busy {
                    let retired_tx = rt.proc.lock().unwrap().retire_cmd();
                    if let Some(tx) = retired_tx {
                        let _ = tx.send(AdapterCmd::Kill);
                    }
                    if is_term {
                        crate::tmux::kill(&crate::tmux::session_name(&sid));
                    }
                } else if self.running_tx(&rt).is_some() {
                    rt.proc.lock().unwrap().restart_pending = true;
                }
                self.set_info_any(&rt, |i| {
                    i.account_id = None;
                    i.account_label = None;
                    if !busy {
                        i.status = SessionStatus::Exited;
                        i.background_tasks.clear();
                    }
                    true
                });
            }
        }
        self.publish_accounts_updated(agent, next_active.map(|a| a.id));
    }

    pub fn on_account_updated(&self, agent: &AgentId, acc: &AccountProfileView) {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            let matches_acc = {
                let i = rt.info.lock().unwrap();
                i.agent_id().as_ref() == Some(agent) && i.account_id.as_deref() == Some(acc.id.as_str())
            };
            if !matches_acc {
                continue;
            }
            self.set_info_any(&rt, |i| {
                if i.account_label.as_deref() == Some(acc.label.as_str()) {
                    return false;
                }
                i.account_label = Some(acc.label.clone());
                true
            });
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let info = rt.info.lock().unwrap().clone();
            if info.account_id.as_deref() != Some(acc.id.as_str()) {
                continue;
            }
            if self.running_tx(&rt).is_some() {
                let desktop = info.computer_use && self.desktop.mcp_config(&info.id).is_some();
                let resolved = self.accounts.resolve(agent, info.account_id.as_deref());
                let expected = self.session_launch_fingerprint(&self.settings.read().unwrap(), &info, desktop, resolved.as_ref());
                let fingerprint_changed = rt.proc.lock().unwrap().mcp_fingerprint != expected;
                if fingerprint_changed {
                    let busy = matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                        || (info.status == SessionStatus::Starting
                            && info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                        || !info.background_tasks.is_empty()
                        || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed);
                    if busy {
                        rt.proc.lock().unwrap().restart_pending = true;
                    } else {
                        // Drop the proc mutex before set_info_any acquires persist_lock, keeping
                        // lock order consistent with event emission (delivery_lock -> persist_lock -> proc).
                        let retired_tx = rt.proc.lock().unwrap().retire_cmd();
                        if let Some(tx) = retired_tx {
                            let _ = tx.send(AdapterCmd::Kill);
                            self.set_info_any(&rt, |i| {
                                i.status = SessionStatus::Exited;
                                i.background_tasks.clear();
                                true
                            });
                        }
                    }
                }
            }
        }
    }

    pub fn on_host_account_activated(&self, agent: &AgentId, account_id: &str, reason: Option<&str>) {
        if let Some(stored) = self.accounts.get_stored(agent, account_id) {
            self.sync_other_host_sessions(agent, None, &stored, reason.unwrap_or("host_switched"));
        }
        self.publish_accounts_updated(agent, Some(account_id.to_string()));
    }

    pub(super) fn sync_other_host_sessions(
        &self,
        agent: &AgentId,
        exclude_sid: Option<&str>,
        to_acc: &crate::accounts::StoredAccount,
        reason: &str,
    ) {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            let info = rt.info.lock().unwrap().clone();
            if info.agent_id().as_ref() != Some(agent) || exclude_sid == Some(info.id.as_str()) {
                continue;
            }
            if !self.session_uses_host_isolation(&info) {
                continue;
            }
            if info.account_id.as_deref() == Some(to_acc.id.as_str()) {
                if info.account_label.as_deref() != Some(to_acc.label.as_str()) {
                    self.set_info_any(&rt, |i| {
                        i.account_label = Some(to_acc.label.clone());
                        true
                    });
                }
                continue;
            }
            self.apply_account_switch(&rt, to_acc, reason, true, true);
        }
    }

    pub async fn switch_session_account_async(
        self: &Arc<Self>,
        sid: &str,
        account_id: &str,
        auto_continue: bool,
    ) -> Result<SessionInfo> {
        let rt = self.get(sid)?;
        let (agent_id, tool_name, mode, cur_account_id) = {
            let i = rt.info.lock().unwrap();
            (i.agent_id(), i.session_kind_str().to_string(), i.mode, i.account_id.clone())
        };
        let Some(agent_id) = agent_id.filter(|a| self.accounts.supports_accounts(a)) else {
            return Err(AppError::unsupported(
                "account.multiAccountUnsupported",
                format!("{tool_name} does not support multi-account switching"),
            )
            .param("tool", tool_name.as_str())
            .param("agent", tool_name.as_str())
            .into());
        };
        let target = self.accounts.get_stored(&agent_id, account_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.targetNotFound",
                format!("Target account not found: {account_id}"),
            )
            .param("id", account_id)
        })?;
        if let Some(acc_driver) = self.accounts.driver(&target.agent) {
            acc_driver.validate_before_switch(&self.accounts, &target)?;
        }

        let switched = cur_account_id.as_deref() != Some(account_id);
        let is_terminal = mode == SessionMode::Terminal;
        let mut was_live_terminal = false;
        if is_terminal && switched {
            self.guess_terminal_session(sid).await;
            let tmux_name = crate::tmux::session_name(sid);
            let retired_tx = {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if rt.deleted.load(Ordering::Acquire) {
                    return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
                }
                let has_tx = self.running_tx(&rt).is_some();
                was_live_terminal = has_tx || crate::tmux::alive(&tmux_name);
                if was_live_terminal {
                    rt.proc.lock().unwrap().retire_cmd()
                } else {
                    None
                }
            };
            if let Some(tx) = retired_tx {
                let _ = tx.send(AdapterCmd::Kill);
            }
            if was_live_terminal && !crate::tmux::kill_and_wait(&tmux_name).await {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }

        let hub2 = self.clone();
        let sid_owned = sid.to_string();
        let aid_owned = account_id.to_string();
        let updated = tokio::task::spawn_blocking(move || {
            let switched_info = hub2.switch_session_account(&sid_owned, &aid_owned, Some("manual"), false)?;
            if auto_continue && switched && mode == SessionMode::Structured {
                hub2.continue_after_manual_switch(&sid_owned, &switched_info);
                return Ok::<_, anyhow::Error>(hub2.info(&sid_owned).unwrap_or(switched_info));
            }
            Ok(switched_info)
        })
        .await??;

        if was_live_terminal {
            rt.term.lock().unwrap().clear();
            let (cols, rows) = rt.proc.lock().unwrap().term_size.unwrap_or((120, 32));
            let hub3 = self.clone();
            let sid_resume = sid.to_string();
            let _ = tokio::task::spawn_blocking(move || hub3.resume(&sid_resume, cols, rows)).await?;
            return Ok(rt.info.lock().unwrap().clone());
        }

        Ok(updated)
    }

    pub fn switch_session_account(
        self: &Arc<Self>,
        sid: &str,
        account_id: &str,
        reason: Option<&str>,
        is_failover: bool,
    ) -> Result<SessionInfo> {
        let rt = self.get(sid)?;
        let info = rt.info.lock().unwrap().clone();
        let Some(agent_id) = info.agent_id().filter(|a| self.accounts.supports_accounts(a)) else {
            return Err(AppError::unsupported(
                "account.multiAccountUnsupported",
                format!("{} does not support multi-account switching", info.session_kind_str()),
            )
            .param("tool", info.session_kind_str())
            .param("agent", info.session_kind_str())
            .into());
        };
        if info.mode == SessionMode::Structured
            && !is_failover
            && matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
        {
            return Err(AppError::busy("account.stopReplyBeforeSwitch", "Stop the current reply before switching accounts").into());
        }
        let to_acc = self.accounts.get_stored(&agent_id, account_id).ok_or_else(|| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "account.targetNotFound",
                format!("Target account not found: {account_id}"),
            )
            .param("id", account_id)
        })?;
        let iso = self.accounts.effective_isolation(&agent_id, to_acc.auth_kind);

        if info.account_id.as_deref() == Some(account_id) {
            if iso == AccountIsolation::HostActive {
                let outcome = self.accounts.activate(&agent_id, &to_acc.id)?;
                if outcome.host_switched {
                    self.sync_other_host_sessions(&agent_id, Some(sid), &to_acc, "host_switched");
                }
                self.publish_accounts_updated(&agent_id, Some(to_acc.id.clone()));
            }
            return Ok(rt.info.lock().unwrap().clone());
        }

        let cancel_reason = if is_failover || reason == Some("rate_limit_failover") {
            "rate_limit_failover"
        } else {
            "account_switched"
        };
        self.cancel_resume(sid, cancel_reason);

        if iso == AccountIsolation::HostActive {
            let outcome = self.accounts.activate(&agent_id, &to_acc.id)?;
            let updated = self.apply_account_switch(
                &rt,
                &to_acc,
                reason.unwrap_or(if is_failover { "auto_failover" } else { "manual" }),
                true,
                false,
            );
            if outcome.host_switched {
                self.sync_other_host_sessions(&agent_id, Some(sid), &to_acc, "host_switched");
            }
            self.publish_accounts_updated(&agent_id, Some(to_acc.id.clone()));
            return Ok(updated);
        }

        let updated = self.apply_account_switch(
            &rt,
            &to_acc,
            reason.unwrap_or(if is_failover { "auto_failover" } else { "manual" }),
            true,
            false,
        );
        self.publish_accounts_updated(&agent_id, None);
        Ok(updated)
    }

    pub(super) fn apply_account_switch(
        &self,
        rt: &Arc<SessionRt>,
        to_acc: &crate::accounts::StoredAccount,
        reason: &str,
        retire_running: bool,
        silent_if_inactive: bool,
    ) -> SessionInfo {
        let cur = rt.info.lock().unwrap().clone();
        let settings = self.settings.read().unwrap().clone();
        let copied = if let Some(ext) = cur.external_id.as_deref() {
            self.agents
                .resolve_session(&cur, &settings)
                .and_then(|a| a.accounts().map(|d| d.preserve_history_on_switch(&self.accounts, &cur, to_acc, ext)))
                .unwrap_or(false)
        } else {
            false
        };
        // Passive host-wide syncs should not wake or append timeline markers on already-exited sessions;
        // Level-2 handoff digests are built lazily on next launch in `spec_for`.
        // Re-check liveness under `delivery_lock` so a concurrent send starting a turn cannot be clobbered.
        if silent_if_inactive {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return rt.info.lock().unwrap().clone();
            }
            let live_cur = rt.info.lock().unwrap().clone();
            let is_terminal = live_cur.mode == SessionMode::Terminal;
            let silent = matches!(live_cur.status, SessionStatus::Exited | SessionStatus::Error)
                && self.running_tx(rt).is_none()
                && live_cur.background_tasks.is_empty()
                && !rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
                && (!is_terminal || !crate::tmux::alive(&crate::tmux::session_name(&live_cur.id)));
            if silent {
                {
                    let mut turn_rt = rt.turn.lock().unwrap();
                    if copied || turn_rt.pending_handoff.as_deref().is_some_and(|h| h.starts_with("<yi-account-handoff>")) {
                        turn_rt.pending_handoff = None;
                    }
                }
                self.set_info_any(rt, |i| {
                    i.account_id = Some(to_acc.id.clone());
                    i.account_label = Some(to_acc.label.clone());
                    i.auto_resume_paused = None;
                    i.limit_hits = 0;
                    if !copied {
                        i.external_id = None;
                        i.synced_users = None;
                    }
                    true
                });
                rt.proc.lock().unwrap().clear_commands();
                return rt.info.lock().unwrap().clone();
            }
        }
        let has_history = cur.external_id.is_some()
            || self.store.count_user_messages(&cur.id).unwrap_or(0) > 0;
        let preserved_context = !has_history || copied;

        if preserved_context {
            rt.turn.lock().unwrap().pending_handoff = None;
        } else if cur.mode == SessionMode::Structured {
            let digest = self.handoff_digest(&cur.id);
            let has_handoff = digest.is_some();
            rt.turn.lock().unwrap().pending_handoff = digest;
            return self.finish_apply_account_switch(rt, &cur, to_acc, reason, retire_running, copied, preserved_context, has_handoff);
        }
        self.finish_apply_account_switch(rt, &cur, to_acc, reason, retire_running, copied, preserved_context, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_apply_account_switch(
        &self,
        rt: &Arc<SessionRt>,
        _cur: &SessionInfo,
        to_acc: &crate::accounts::StoredAccount,
        reason: &str,
        retire_running: bool,
        copied: bool,
        _preserved_context: bool,
        has_handoff: bool,
    ) -> SessionInfo {
        let _delivery = rt.delivery_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return rt.info.lock().unwrap().clone();
        }
        // Always re-read live `rt.info` under `delivery_lock` rather than trusting any pre-lock
        // snapshot so a concurrent turn that started during account prep is never retired mid-flight.
        let live = rt.info.lock().unwrap().clone();
        let is_terminal = live.mode == SessionMode::Terminal;
        let busy = live.mode == SessionMode::Structured
            && (matches!(live.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || (live.status == SessionStatus::Starting
                    && live.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                || !live.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed));
        if retire_running && !busy {
            let retired_tx = rt.proc.lock().unwrap().retire_cmd();
            if let Some(tx) = retired_tx {
                let _ = tx.send(AdapterCmd::Kill);
            }
            if is_terminal {
                crate::tmux::kill(&crate::tmux::session_name(&live.id));
            }
        } else if self.running_tx(rt).is_some() {
            rt.proc.lock().unwrap().restart_pending = true;
        }

        let from_id = live.account_id.clone();
        let from_label = live.account_label.clone();
        let retired = retire_running && !busy && self.running_tx(rt).is_none();
        self.set_info_any(rt, |i| {
            i.account_id = Some(to_acc.id.clone());
            i.account_label = Some(to_acc.label.clone());
            i.auto_resume_paused = None;
            i.limit_hits = 0;
            if !copied {
                i.external_id = None;
                i.synced_users = None;
            }
            if retired
                && (is_terminal || matches!(i.status, SessionStatus::Idle | SessionStatus::Starting))
            {
                i.status = SessionStatus::Exited;
                i.pending_permissions = 0;
                i.pending = None;
                i.background_tasks.clear();
                i.model_config_pending = false;
                if let Some(t) = &mut i.turn {
                    t.activity = None;
                    t.ended_at.get_or_insert(now_ms());
                }
            }
            true
        });

        let context_carried = if copied {
            "native_resume".to_string()
        } else if live.mode == SessionMode::Structured && has_handoff {
            "summary_injected".to_string()
        } else {
            "fresh".to_string()
        };
        self.emit(
            &live.id,
            0,
            EventBody::AccountSwitched {
                from_id,
                from_label,
                to_id: to_acc.id.clone(),
                to_label: to_acc.label.clone(),
                reason: if reason == "rate_limit_failover" {
                    "rate_limit".to_string()
                } else if reason == "host_switched" {
                    "host_active".to_string()
                } else {
                    reason.to_string()
                },
                context_carried,
            },
        );
        rt.info.lock().unwrap().clone()
    }

    pub(super) fn failover_continue_text(&self, info: &SessionInfo) -> String {
        if self.prefer_zh_reply(info) {
            FAILOVER_CONTINUE_ZH
        } else {
            FAILOVER_CONTINUE_EN
        }
        .to_string()
    }

    pub(super) fn manual_switch_continue_text(&self, info: &SessionInfo) -> String {
        if self.prefer_zh_reply(info) {
            SWITCH_CONTINUE_ZH
        } else {
            SWITCH_CONTINUE_EN
        }
        .to_string()
    }

    fn continue_after_manual_switch(self: &Arc<Self>, sid: &str, info: &SessionInfo) {
        if let Ok(rt) = self.get(sid) {
            let status_busy = matches!(
                rt.info.lock().unwrap().status,
                SessionStatus::Running | SessionStatus::WaitingPermission
            );
            let restart_pending = rt.proc.lock().unwrap().restart_pending;
            if status_busy || restart_pending {
                return;
            }
        }
        let text = self.manual_switch_continue_text(info);
        if let Err(e) = self.send_with_delivery(
            sid,
            &text,
            vec![],
            true,
            SendDelivery::Queue,
            None,
            vec![],
            false,
        ) {
            let detail = ErrorDetail::new("account.failoverContinueFailed")
                .param_cause("cause", error_detail_of(&e), e.to_string());
            self.emit(
                sid,
                0,
                EventBody::error_coded(detail, format!("Auto-continue after switching to backup account failed: {e}")),
            );
        }
    }
}

fn limit_event(phase: &str, resets_at: Option<i64>, limit: Option<String>, resume_at: Option<i64>, reason: Option<&str>) -> EventBody {
    EventBody::RateLimit { phase: phase.into(), resets_at, limit, resume_at, reason: reason.map(str::to_string) }
}

/// When to send the continue message, or why not: off (turned off in settings) / far (resets more than a day out) /
/// repeated (hit again right after continuing more than `max_hits` times; 0 means unlimited)
pub(super) fn resume_decision(enabled: bool, resets_at: i64, hits: u32, max_hits: u32, now: i64) -> Result<i64, &'static str> {
    if !enabled {
        Err("off")
    } else if resets_at - now > AUTO_RESUME_HORIZON_MS {
        Err("far")
    } else if max_hits > 0 && hits > max_hits {
        Err("repeated")
    } else {
        Ok(resets_at.max(now) + AUTO_RESUME_DELAY_MS)
    }
}

/// From a `tools.quota` result: when the exhausted window (usedPercent ≥ 100) resets, in ms. resetsAt is ms or an ISO string
pub(super) fn exhausted_reset(q: &Value, now: i64) -> Option<i64> {
    q["windows"]
        .as_array()?
        .iter()
        .filter(|w| w["usedPercent"].as_f64().is_some_and(|p| p >= 100.0))
        .filter_map(|w| w["resetsAt"].as_i64().or_else(|| w["resetsAt"].as_str().and_then(crate::util::parse_iso)))
        .filter(|&r| r > now)
        .max()
}
