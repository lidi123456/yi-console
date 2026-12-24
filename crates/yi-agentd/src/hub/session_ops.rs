//! Session lifecycle operations: mode and permission switching, clear/compact/resume/relaunch, process retirement, deletion, and settings updates.

use super::*;

impl Hub {
    /// Refresh after the current turn, or lazily before the next message of an idle session.
    pub fn mcp_settings_changed(&self, old: &DaemonSettings, new: &DaemonSettings) {
        let mem_toggled = old.memory.enabled != new.memory.enabled;
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            let need_restart = {
                let info = rt.info.lock().unwrap();
                let aid = info.agent_id();
                let perm = info.permission_mode.as_deref().unwrap_or("default");
                let agent_new = self.agents.resolve_session(&info, new);
                let agent_old = self.agents.resolve_session(&info, old);
                let agent_changed = match (&agent_old, &agent_new) {
                    (Some(a), Some(_)) => a.settings_changed(old, new, perm),
                    (None, None) => false,
                    _ => true,
                };
                let supports_mcp = agent_new.as_ref().is_some_and(|a| a.capabilities(new).mcp);
                let old_mcp = aid
                    .as_ref()
                    .map(|id| crate::mcp::selected_for_agent(old, id))
                    .unwrap_or_default();
                let new_mcp = aid
                    .as_ref()
                    .map(|id| crate::mcp::selected_for_agent(new, id))
                    .unwrap_or_default();
                info.mode == SessionMode::Structured
                    && matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    && (old_mcp != new_mcp
                        || (mem_toggled && supports_mcp)
                        || agent_changed)
            };
            if need_restart {
                rt.proc.lock().unwrap().restart_pending = true;
            }
        }
    }

    /// Broadcast updated unified AI agent detection status to all connected clients.
    /// `server.rs` projects `EV_AGENTS_UPDATED` into legacy `EV_ACP_AGENTS_UPDATED` for v1 connections.
    pub fn agents_changed(&self, agents: Vec<AgentInfo>) {
        let _ = self.bus.send(Arc::new(Outbound {
            session_id: None,
            method: methods::EV_AGENTS_UPDATED,
            params: json!({ "agents": agents }),
        }));
    }

    /// Broadcast that host personal memories or pending proposals changed.
    pub fn memory_changed(&self) {
        let _ = self.bus.send(Arc::new(Outbound {
            session_id: None,
            method: methods::EV_MEMORY_CHANGED,
            params: json!({}),
        }));
    }

    /// Change what a session was launched with (client MCP servers, appended system prompt, Bot link). A running turn
    /// keeps its process and restarts when it ends; an idle process restarts before the next message (`send`)
    fn update_launch(&self, id: &str, change: impl FnOnce(&mut SessionInfo) -> Result<bool>) -> Result<SessionInfo> {
        let rt = self.get(id)?;
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let (info, relaunch) = {
            let mut info = rt.info.lock().unwrap();
            let relaunch = change(&mut info)?;
            (info.clone(), relaunch)
        };
        if relaunch && matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission) {
            rt.proc.lock().unwrap().restart_pending = true;
        }
        self.store.save_session(&info)?;
        self.broadcast_updated(&info);
        Ok(info)
    }

    pub fn attach_bots(&self, engine: Arc<yi_bots::Engine>) {
        let _ = self.bots.set(engine);
    }

    pub fn bots(&self) -> Result<Arc<yi_bots::Engine>> {
        self.bots.get().cloned().ok_or_else(|| {
            AppError::coded(
                error_codes::INTERNAL,
                "bots.notStarted",
                "Bot engine is not initialized",
            )
            .into()
        })
    }

    pub fn set_client_mcp(&self, id: &str, list: Vec<ClientMcp>) -> Result<SessionInfo> {
        let settings = self.settings.read().unwrap().clone();
        crate::clientmcp::validate(&list, &settings)?;
        let rt = self.get(id)?;
        let mut mark_notice_dirty = false;
        let info = self.update_launch(id, |info| {
            let supports_mcp = self
                .agents
                .resolve_session(info, &settings)
                .is_some_and(|a| a.capabilities(&settings).mcp);
            if !list.is_empty() && (info.mode != SessionMode::Structured || !supports_mcp) {
                return Err(AppError::unsupported("clientMcp.chatModeOnly", "Client MCP can only be used in AI chat mode").into());
            }
            let relaunch = client_mcp_fingerprint_keys(&info.client_mcp)
                != client_mcp_fingerprint_keys(&list);
            if relaunch {
                let prev_with_instructions: HashSet<&str> = info
                    .client_mcp
                    .iter()
                    .filter(|m| m.instructions.as_deref().is_some_and(|s| !s.trim().is_empty()))
                    .map(|m| m.name.as_str())
                    .collect();
                mark_notice_dirty = list.iter().any(|m| {
                    m.instructions
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                        && !prev_with_instructions.contains(m.name.as_str())
                });
            }
            info.client_mcp = list;
            Ok(relaunch)
        })?;
        if mark_notice_dirty {
            rt.proc.lock().unwrap().client_mcp_notice_dirty = true;
        }
        Ok(info)
    }

    pub fn set_system_prompt(&self, id: &str, prompt: Option<String>) -> Result<SessionInfo> {
        let prompt = prompt.filter(|s| !s.trim().is_empty());
        let rt = self.get(id)?;
        let mut changed = false;
        let info = self.update_launch(id, |info| {
            changed = info.append_system_prompt != prompt;
            info.append_system_prompt = prompt;
            Ok(changed)
        })?;
        if changed {
            rt.proc.lock().unwrap().prompt_dirty = true;
        }
        Ok(info)
    }

    pub fn set_bot(&self, id: &str, bot: Option<BotLink>) -> Result<SessionInfo> {
        let adopting = bot.is_some();
        let info = self.update_launch(id, |info| {
            if bot.is_some()
                && (info.mode != SessionMode::Structured || !self.session_supports_mcp(info))
            {
                let name = info.session_kind_str();
                return Err(AppError::coded(
                    error_codes::UNSUPPORTED,
                    "bots.toolUnsupported",
                    format!("Bot and task sessions require an AI agent with MCP enabled: {name}"),
                )
                .param("tool", name.as_str())
                .into());
            }
            if bot.as_ref().is_some_and(|b| b.role == "task") {
                info.user_taken_over = false;
            }
            info.bot = bot;
            Ok(false)
        })?;
        if adopting {
            self.schedules.pause_for_bot_adoption(self, id);
            return self.info(id);
        }
        Ok(info)
    }

    /// Active scheduled task ID if the session is currently executing an unattended scheduled turn.
    pub fn active_schedule_id(&self, sid: &str) -> Option<String> {
        self.get(sid)
            .ok()
            .and_then(|rt| rt.turn.lock().unwrap().active_schedule_id.clone())
    }

    /// Update in-memory `SessionInfo.schedule_count` / `active_schedule_count` (derived from
    /// `session_schedules`) and broadcast `EV_SESSION_UPDATED` when changed.
    pub fn set_schedule_counts(&self, sid: &str, total_count: u32, active_count: u32) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let updated = {
            let mut info = rt.info.lock().unwrap();
            if info.schedule_count == Some(total_count) && info.active_schedule_count == active_count {
                return;
            }
            info.schedule_count = Some(total_count);
            info.active_schedule_count = active_count;
            info.clone()
        };
        self.broadcast_updated(&updated);
    }

    /// Update in-memory `SessionInfo.active_schedule_count` (derived from `session_schedules`)
    /// and broadcast `EV_SESSION_UPDATED` when changed.
    #[allow(dead_code)]
    pub fn set_active_schedule_count(&self, sid: &str, count: u32) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let updated = {
            let mut info = rt.info.lock().unwrap();
            if info.active_schedule_count == count {
                return;
            }
            info.active_schedule_count = count;
            info.clone()
        };
        self.broadcast_updated(&updated);
    }

    /// Remove any queued scheduled trigger(s) from `sid`'s pending queue (e.g. when a schedule
    /// is paused, deleted, or the session is adopted by a Bot).
    pub fn remove_queued_schedule(&self, sid: &str, schedule_id: Option<&str>) {
        let Ok(rt) = self.get(sid) else {
            return;
        };
        let _delivery = rt.delivery_lock.lock().unwrap();
        let removed = {
            let mut q = rt.queue.lock().unwrap();
            let before = q.len();
            q.retain(|it| {
                if it.origin.as_deref() != Some(crate::scheduler::SCHEDULE_ORIGIN) {
                    return true;
                }
                match schedule_id {
                    Some(target) => it.schedule_id.as_deref() != Some(target),
                    None => false,
                }
            });
            q.len() != before
        };
        if removed {
            self.sync_queue(&rt);
        }
    }

    /// Compact context: every tool understands /compact (the adapter turns it into thread/compact/start for Codex), sent as a normal message
    pub fn compact(self: &Arc<Self>, id: &str) -> Result<()> {
        let info = self.get(id)?.info.lock().unwrap().clone();
        if info.mode == SessionMode::Terminal || info.tool == ToolKind::Shell {
            return Err(AppError::unsupported("session.terminalCompactHint", "In terminal mode, type /compact directly in the terminal").into());
        }
        self.send(id, "/compact", vec![], true, None)
    }

    /// /clear: end the tool process, delete the chat history, reset usage and forget the tool session id; the next message starts a new tool session.
    /// The Yi Console session (id, title, directory, model, permission mode, bottom terminal) stays; a reply in progress is interrupted
    pub async fn clear(self: &Arc<Self>, id: &str) -> Result<()> {
        self.revoke_desktop(id);
        let rt = self.get(id)?;
        let (old, _clear_guard) = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if rt.worktree_busy.load(Ordering::Acquire) {
                return Err(AppError::busy("session.enteringWorktree", "Session is moving to a worktree, please wait").into());
            }
            if rt.transitioning.load(Ordering::Acquire) {
                return Err(AppError::busy("session.switchingMode", "Session is switching mode, please wait").into());
            }
            if rt
                .clearing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(AppError::busy("session.clearing", "Session is clearing, please wait").into());
            }
            let guard = FlagGuard(&rt.clearing);
            {
                let i = rt.info.lock().unwrap();
                if i.mode == SessionMode::Terminal || i.tool == ToolKind::Shell {
                    return Err(AppError::unsupported("session.terminalClearHint", "In terminal mode, type /clear directly in the terminal").into());
                }
                if !i.tool.has_process() {
                    return Err(AppError::unsupported("session.filesNoConversation", "Files sessions have no conversation").into());
                }
            }
            // Invalidate the generation and bump resume_token first so late events or timers cannot race clear.
            rt.turn.lock().unwrap().resume_token += 1;
            let old = rt.proc.lock().unwrap().invalidate();
            (old, guard)
        };
        if let Some(tx) = old {
            let _ = tx.send(AdapterCmd::Kill);
            for _ in 0..40 {
                if tx.is_closed() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        let info = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Ok(());
            }
            let (info, stale_ref) = {
                let _persist = rt.persist_lock.lock().unwrap();
                if rt.deleted.load(Ordering::Acquire) {
                    return Ok(());
                }
                let info = {
                    let mut i = rt.info.lock().unwrap();
                    i.external_id = None;
                    i.synced_users = None;
                    i.usage = Default::default();
                    i.context_percent = None;
                    i.status = SessionStatus::Exited;
                    i.pending_permissions = 0;
                    i.queued.clear();
                    i.queue_paused = None;
                    i.restart_interrupted = false;
                    i.background_tasks.clear();
                    i.auto_resume = None;
                    i.auto_resume_paused = None;
                    i.limit_hits = 0;
                    i.pending = None;
                    i.turn = None;
                    i.checkpoints.clear();
                    i.clone()
                };
                let stale_ref = rt.reset_runtime_state(ResetKind::Clear);
                let _ = self.store.save_queue(id, "[]");
                self.console_mcp.clear_pending_confirms(id);
                self.store.delete_events(id)?;
                self.store.save_session(&info)?;
                self.broadcast_updated(&info);
                (info, stale_ref)
            };
            if let Some(r) = stale_ref {
                crate::gitops::delete_ref(&info.cwd, &r);
            }
            // Images and attachments in the chat are only referenced by the deleted records, so delete them too
            if safe_sid(id) {
                let _ = std::fs::remove_dir_all(uploads_dir(id));
                crate::gitops::delete_session_checkpoints(&info.cwd, id);
            }
            // seq keeps counting up; emit inside delivery_lock so no concurrent prompt interleaves before Cleared.
            self.emit(id, 0, EventBody::Cleared {});
            info
        };
        let _ = info;
        Ok(())
    }

    /// Restart an exited session (without sending a message), to view an ACP tool's history or reopen a terminal
    pub fn resume(self: &Arc<Self>, id: &str, cols: u16, rows: u16) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        if self.running_tx(&rt).is_some() {
            return Ok(());
        }
        let info = rt.info.lock().unwrap().clone();
        if !info.tool.has_process() {
            return Ok(());
        }
        let replay = self.needs_history_replay(&info);
        let spec = self.spec_for(&info, replay, cols, rows)?;
        self.launch_if_stopped(&rt, spec).map(|_| ())
    }

    /// Switch between chat mode and terminal mode, continuing the same tool session.
    /// To terminal: record how many user messages the tool session already has, and resume in the tool's interactive UI;
    /// back to chat: import only what was said in the terminal (Claude / Codex read the tool log; Cursor / Kiro replay and skip the earlier part)
    pub async fn set_mode(self: &Arc<Self>, id: &str, mode: SessionMode) -> Result<()> {
        let rt = self.get(id)?;
        let (info_mode, _mode_guard) = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if rt.clearing.load(Ordering::Acquire) {
                return Err(AppError::busy("session.clearing", "Session is clearing, please wait").into());
            }
            if rt.worktree_busy.load(Ordering::Acquire) {
                return Err(AppError::busy("session.enteringWorktree", "Session is moving to a worktree, please wait").into());
            }
            if rt
                .transitioning
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(AppError::busy("session.switchingMode", "Session is switching mode, please wait").into());
            }
            let guard = FlagGuard(&rt.transitioning);
            let info = rt.info.lock().unwrap().clone();
            if info.tool == ToolKind::Shell || info.parent_id.is_some() {
                return Err(AppError::unsupported("session.shellNoChatMode", "Plain terminal sessions do not have a chat mode").into());
            }
            if !info.tool.has_process() {
                return Err(AppError::unsupported("session.filesNoModeSwitch", "Files sessions cannot switch mode").into());
            }
            let settings = self.settings.read().unwrap().clone();
            if mode == SessionMode::Terminal
                && !self
                    .agents
                    .resolve_session(&info, &settings)
                    .is_some_and(|a| a.capabilities(&settings).terminal)
            {
                return Err(AppError::unsupported(
                    "acp.terminalUnsupported",
                    "This agent supports chat mode only",
                )
                .into());
            }
            if info.mode == mode {
                return Ok(());
            }
            rt.turn.lock().unwrap().resume_token += 1;
            (info.mode, guard)
        };
        self.revoke_desktop(id);
        // Automatic continue only works in chat mode
        self.cancel_resume(id, "mode");
        self.clear_auto_resume_paused(id);
        // Codex / Cursor / Kiro in the terminal that haven't recorded a tool session id yet: look it up in the tool history first
        self.guess_terminal_session(id).await;
        // End the current process. Invalidate the generation first so the old process's exit status and code aren't recorded on the session
        let old = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let old = rt.proc.lock().unwrap().invalidate();
            if let Some(tx) = &old {
                let _ = tx.send(AdapterCmd::Kill);
            }
            old
        };
        if info_mode == SessionMode::Terminal {
            // Switched away by the user: the program in tmux ends too; continue once it has exited
            if !crate::tmux::kill_and_wait(&crate::tmux::session_name(id)).await {
                // No tmux: the adapter kills the process on Kill directly; leave a little time to wrap up
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        } else if let Some(tx) = old {
            // Wait for the chat-mode tool process to exit, so two processes don't write the same tool session at once
            for _ in 0..40 {
                if tx.is_closed() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        let hub = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || hub.finish_set_mode(&id, mode)).await?
    }

    fn finish_set_mode(self: &Arc<Self>, id: &str, mode: SessionMode) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let cur = rt.info.lock().unwrap().clone();
        let settings = self.settings.read().unwrap().clone();
        let agent = self.agents.resolve_session(&cur, &settings);
        let hist = agent.as_ref().and_then(|a| a.history());
        let offline = hist.is_some_and(|h| h.offline_readable_on_mode_switch());
        let history = |ext: &Option<String>| {
            ext.as_deref()
                .and_then(|e| hist.and_then(|h| h.read_offline(e, None).ok()))
        };
        let mut import = vec![];
        let mut skip = 0;
        let mut synced_users = cur.synced_users;
        let mut next_external_id = cur.external_id.clone();
        if mode == SessionMode::Terminal {
            let users = if offline {
                history(&next_external_id).map(|evs| count_users(&evs)).unwrap_or(0)
            } else {
                self.store.count_user_messages(id)? as usize
            };
            synced_users = Some(users as u32);
            // A session where nothing was said may have no record on the agent side, and resume would fail;
            // pinned-id agents handle it via --session-id in prepare_launch.
            if users == 0 && !offline {
                next_external_id = None;
            }
        } else {
            skip = synced_users.take().unwrap_or(0) as usize;
            let data_dir = cur
                .agent_id()
                .and_then(|aid| self.accounts.resolve(&aid, cur.account_id.as_deref()))
                .and_then(|r| r.data_dir);
            let pins_id = agent
                .as_ref()
                .and_then(|a| a.terminal())
                .is_some_and(|t| t.pins_session_id());
            if pins_id
                && next_external_id
                    .as_deref()
                    .is_some_and(|e| hist.is_some_and(|h| !h.session_exists(e, data_dir.as_deref())))
            {
                // Opened in terminal mode but nothing was said, so there is no session to continue.
                next_external_id = None;
            }
            if offline {
                import = history(&next_external_id).map(|evs| after_users(evs, skip)).unwrap_or_default();
            }
        }
        if let (Some(h), Some(ext)) = (hist, &next_external_id) {
            if let Err(e) = h.on_mode_switch(ext, &cur.cwd, mode == SessionMode::Terminal) {
                crate::warn!(
                    "failed to migrate {} session {ext} to {} mode: {e}",
                    cur.session_kind_str(),
                    if mode == SessionMode::Terminal { "terminal" } else { "chat" }
                );
            }
        }
        let (info, stale_ref) = {
            let settings_now = self.settings.read().unwrap().clone();
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let info = {
                let mut i = rt.info.lock().unwrap();
                let allowed_modes = self
                    .agents
                    .resolve_session(&i, &settings_now)
                    .map(|a| a.permission_modes(mode))
                    .unwrap_or(&[]);
                i.external_id = next_external_id;
                i.synced_users = synced_users;
                i.mode = mode;
                i.permission_mode = i
                    .permission_mode
                    .clone()
                    .filter(|m| allowed_modes.contains(&m.as_str()));
                // Mark it exited, so launch is sure to broadcast the new session info when it reports Starting
                i.status = SessionStatus::Exited;
                i.pending_permissions = 0;
                i.queued.clear();
                i.queue_paused = None;
                i.restart_interrupted = false;
                i.background_tasks.clear();
                i.pending = None;
                i.turn = None;
                i.clone()
            };
            let stale_ref = rt.reset_runtime_state(ResetKind::ModeSwitch);
            let _ = self.store.save_queue(id, "[]");
            self.store.save_session(&info)?;
            self.broadcast_updated(&info);
            (info, stale_ref)
        };
        if let Some(r) = stale_ref {
            crate::gitops::delete_ref(&info.cwd, &r);
        }
        drop(_delivery);

        let (key, text) = if mode == SessionMode::Terminal {
            ("session.switchedToTerminal", "Switched to terminal mode")
        } else {
            ("session.switchedToChat", "Switched to chat mode")
        };
        self.emit(id, 0, EventBody::system_coded(ErrorDetail::new(key), text));
        for ev in import {
            self.emit(id, 0, ev);
        }
        // Cursor / Kiro can't read history offline; have the tool replay via session/load and skip what's already in the chat
        let replay = mode == SessionMode::Structured && !offline && info.external_id.is_some();
        let mut spec = self.spec_for(&info, replay, 120, 32)?;
        spec.replay_skip = skip;
        // In terminal mode, start_when_sized waits for the frontend to report its size before starting the process
        self.launch(&rt, spec)
    }

    /// The last background task (or adapter wakeup watch) ended: a deferred worktree migration or restart held back for it
    /// (permission mode or account switch) runs now if the session is idle; a running turn does it at its end (`after_turn`)
    pub(super) fn restart_when_settled(self: &Arc<Self>, sid: &str, gen: u64) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        let settled = {
            let i = rt.info.lock().unwrap();
            i.status == SessionStatus::Idle
                && i.background_tasks.is_empty()
                && !rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
        };
        if !settled {
            return;
        }
        self.collab.on_turn_settled(
            self,
            sid,
            None,
            !rt.queue.lock().unwrap().is_empty(),
            false,
        );
        if let Some(req) = rt.turn.lock().unwrap().pending_enter_worktree.take() {
            self.run_deferred_enter_worktree(sid, &rt, req, false);
            return;
        }
        if !std::mem::take(&mut rt.proc.lock().unwrap().restart_pending) {
            return;
        }
        let (hub, sid) = (self.clone(), sid.to_string());
        // Run off the adapter task and off the tokio async worker thread (relaunch calls blocking spec_for/spawn),
        // re-verifying settled state under delivery_lock so a newly started turn is never killed mid-flight.
        tokio::task::spawn_blocking(move || {
            let err = {
                let _delivery = rt.delivery_lock.lock().unwrap();
                let still_settled = !rt.deleted.load(Ordering::Acquire) && {
                    let i = rt.info.lock().unwrap();
                    i.status == SessionStatus::Idle
                        && i.background_tasks.is_empty()
                        && !rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
                };
                if hub.alive(&sid, gen).is_none() {
                    return;
                }
                if !still_settled {
                    if !rt.deleted.load(Ordering::Acquire) {
                        rt.proc.lock().unwrap().restart_pending = true;
                    }
                    return;
                }
                if let Err(e) = hub.relaunch(&rt) {
                    rt.proc.lock().unwrap().restart_pending = true;
                    let detail = ErrorDetail::new("session.restartFailed")
                        .param_cause("cause", error_detail_of(&e), e.to_string());
                    hub.emit(&sid, 0, EventBody::error_coded(detail, format!("Failed to restart session: {e}")));
                    return;
                }
                if rt.deleted.load(Ordering::Acquire) || rt.busy_transition_error().is_some() {
                    return;
                }
                hub.dispatch_next_queued_locked(&rt, false, false)
            };
            if let Some(e) = err {
                let detail = ErrorDetail::new("session.sendQueuedFailed")
                    .param_cause("cause", error_detail_of(&e), e.to_string());
                hub.emit(&sid, 0, EventBody::error_coded(detail, format!("Failed to send queued message: {e}")));
            }
        });
    }

    /// End the current process and start it again with the session's current settings (continuing the same tool session)
    pub(super) fn relaunch(self: &Arc<Self>, rt: &Arc<SessionRt>) -> Result<()> {
        let info = rt.info.lock().unwrap().clone();
        // Refresh a deferred Level-2 account handoff digest right before relaunch so events produced after the switch aren't missed
        if info.external_id.is_none() && info.mode == SessionMode::Structured {
            let needs_refresh = rt
                .turn
                .lock()
                .unwrap()
                .pending_handoff
                .as_deref()
                .is_some_and(|h| h.starts_with("<yi-account-handoff>"));
            if needs_refresh {
                if let Some(fresh) = self.handoff_digest(&info.id) {
                    rt.turn.lock().unwrap().pending_handoff = Some(fresh);
                }
            }
        }
        let spec = self.spec_for(&info, false, 120, 32)?;
        rt.watch_active.store(false, std::sync::atomic::Ordering::Relaxed);
        let old = {
            let mut proc = rt.proc.lock().unwrap();
            if proc.running_tx().is_some() {
                // Retire the old generation first: its exit would otherwise show "process ended" before the new process starts
                proc.retire_cmd()
            } else {
                None
            }
        };
        if let Some(tx) = old {
            let _ = tx.send(AdapterCmd::Kill);
            if spec.resume.is_some() {
                // Wait briefly for the previous process to exit before respawning on the same
                // native session (`external_id`) so two processes do not race on native session locks.
                for _ in 0..60 {
                    if tx.is_closed() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
        self.launch(rt, spec)
    }

    pub fn interrupt(&self, id: &str) -> Result<()> {
        let _ = self.desktop.change(id, "pause");
        self.desktop.cancel_pending_confirms(self, id);
        let _ = self.browsers.change(id, "pause");
        let rt = self.get(id)?;
        let tx = self.running_tx(&rt).ok_or_else(|| AppError::i18n("session.notRunning", "Session is not running"))?;
        rt.turn.lock().unwrap().interrupted = true;
        tx.send(AdapterCmd::Interrupt)
            .map_err(|_| AppError::i18n("session.ended", "Session has ended").into())
    }

    /// Switch permission mode: recorded on the session (kept on resume), and the tool switches right away if running
    pub fn set_permission_mode(self: &Arc<Self>, id: &str, mode: &str) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        let info = {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let settings_now = self.settings.read().unwrap().clone();
            let info = {
                let mut i = rt.info.lock().unwrap();
                if i.mode == SessionMode::Terminal {
                    return Err(AppError::unsupported(
                        "perm.terminalLockedAtStart",
                        "Approval mode in terminal mode is fixed at startup; start a new session to change it",
                    )
                    .into());
                }
                let allowed_modes = self
                    .agents
                    .resolve_session(&i, &settings_now)
                    .map(|a| a.permission_modes(i.mode))
                    .unwrap_or(&[]);
                if !allowed_modes.contains(&mode) {
                    let label = i.session_kind_str();
                    return Err(AppError::unsupported(
                        "perm.modeUnsupported",
                        format!("{label} does not support approval mode: {mode}"),
                    )
                    .param("tool", label.as_str())
                    .param("agent", label.as_str())
                    .param("mode", mode)
                    .into());
                }
                i.permission_mode = Some(mode.to_string());
                i.clone()
            };
            self.store.save_session(&info)?;
            self.broadcast_updated(&info);
            info
        };
        let Some(tx) = self.running_tx(&rt) else {
            return Ok(());
        };
        let launched = rt.proc.lock().unwrap().launched_mode.clone();
        let settings = self.settings.read().unwrap().clone();
        let restart = self
            .agents
            .resolve_session(&info, &settings)
            .is_some_and(|a| a.requires_restart_on_perm_change(&launched, mode, &settings));
        if restart {
            let busy = matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || (info.status == SessionStatus::Starting
                    && info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                || !info.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed);
            if busy {
                rt.proc.lock().unwrap().restart_pending = true;
            } else {
                self.relaunch(&rt)?;
            }
            return Ok(());
        }
        rt.proc.lock().unwrap().restart_pending = false;
        let _ = tx.send(AdapterCmd::SetPermissionMode(mode.to_string()));
        Ok(())
    }

    pub fn command(&self, id: &str, cmd: AdapterCmd) -> Result<()> {
        let rt = self.get(id)?;
        if let AdapterCmd::PtyResize { cols, rows } = &cmd {
            if *cols > 0 && *rows > 0 {
                rt.proc.lock().unwrap().term_size = Some((*cols, *rows));
            }
        }
        let tx = self.running_tx(&rt).ok_or_else(|| AppError::i18n("session.notRunning", "Session is not running"))?;
        tx.send(cmd)
            .map_err(|_| AppError::i18n("session.ended", "Session has ended").into())
    }

    /// Sessions with a tool process open in chat mode (terminal mode and shells don't count: they may contain programs the user started)
    fn live_structured(&self) -> Vec<(Arc<SessionRt>, SessionInfo)> {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        list.into_iter()
            .filter(|rt| self.running_tx(rt).is_some())
            .map(|rt| {
                let info = rt.info.lock().unwrap().clone();
                (rt, info)
            })
            .filter(|(_, i)| i.mode == SessionMode::Structured && i.tool != ToolKind::Shell)
            .collect()
    }

    /// Whether this process can be ended without losing anything: not replying, no queued messages, no background tasks.
    /// Idle ones need a tool session id (to reconnect later); errored ones lose nothing by ending;
    /// with `waiting`, those awaiting approval count too (the approval is voided and redone on the next message)
    pub(super) fn releasable(rt: &SessionRt, info: &SessionInfo, waiting: bool) -> bool {
        let queue_empty = rt.queue.lock().unwrap().is_empty();
        if !queue_empty
            || !info.background_tasks.is_empty()
            || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        match info.status {
            SessionStatus::Idle => info.external_id.is_some() && rt.turn.lock().unwrap().pending.is_empty(),
            SessionStatus::Error => true,
            SessionStatus::WaitingPermission => waiting,
            _ => false,
        }
    }

    /// Before upgrading `agent_id`: count busy sessions and optionally release idle chat sessions.
    pub fn agent_in_use(
        &self,
        agent_id: &AgentId,
        release: bool,
    ) -> (usize, Vec<mpsc::UnboundedSender<AdapterCmd>>) {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let (mut busy, mut released) = (0, vec![]);
        for rt in list {
            let Some(tx) = self.running_tx(&rt) else { continue };
            let info = rt.info.lock().unwrap().clone();
            if info.agent_id().as_ref() != Some(agent_id) {
                continue;
            }
            if info.mode == SessionMode::Structured {
                if !Self::releasable(&rt, &info, false) {
                    busy += 1;
                } else if release {
                    crate::info!(
                        "stopping idle {} session {} process before upgrade",
                        agent_id.as_str(),
                        info.id
                    );
                    let _ = tx.send(AdapterCmd::Kill);
                    released.push(tx);
                }
            } else if cfg!(windows) {
                busy += 1;
            }
        }
        (busy, released)
    }

    /// Legacy wrapper around `agent_in_use` for built-in `ToolKind`.
    pub fn tool_in_use(&self, tool: ToolKind, release: bool) -> (usize, Vec<mpsc::UnboundedSender<AdapterCmd>>) {
        if let Some(id) = AgentId::from_tool_kind(tool, None) {
            return self.agent_in_use(&id, release);
        }
        (0, vec![])
    }

    /// End tool processes idle for too long (each takes about 100–250MB of memory); the session log and tool session id remain,
    /// and send restarts the original session automatically on the next message. Processes waiting too long for approval, or errored but not exited, are ended too
    pub fn release_idle(&self) {
        let minutes = self
            .settings
            .read()
            .unwrap()
            .idle_release_minutes
            .unwrap_or(yi_proto::DEFAULT_IDLE_RELEASE_MINUTES);
        if minutes == 0 {
            return;
        }
        let cutoff = crate::util::now_ms() - minutes as i64 * 60_000;
        for (rt, info) in self.live_structured() {
            if info.updated_at >= cutoff || !Self::releasable(&rt, &info, true) {
                continue;
            }
            if let Some(tx) = self.running_tx(&rt) {
                crate::info!("session {} idle for over {minutes} minutes; stopping tool process", info.id);
                let _ = tx.send(AdapterCmd::Kill);
            }
        }
    }

    /// Before starting a chat-mode tool process for `id`, make sure the number open at once stays within the limit:
    /// when over, end idle processes in order of least recent activity. If all are busy, go over for now and reclaim once they're idle
    pub(super) fn make_room(&self, id: &str) {
        let max = self
            .settings
            .read()
            .unwrap()
            .max_live_processes
            .unwrap_or(yi_proto::DEFAULT_MAX_LIVE_PROCESSES) as usize;
        if max == 0 {
            return;
        }
        let live: Vec<_> = self.live_structured().into_iter().filter(|(_, i)| i.id != id).collect();
        let over = (live.len() + 1).saturating_sub(max);
        if over == 0 {
            return;
        }
        let mut idle: Vec<_> = live.into_iter().filter(|(rt, i)| Self::releasable(rt, i, false)).collect();
        idle.sort_by_key(|(_, i)| i.updated_at);
        for (rt, info) in idle.into_iter().take(over) {
            if let Some(tx) = self.running_tx(&rt) {
                crate::info!("tool process limit ({max}) reached; stopping least recently used session {}", info.id);
                let _ = tx.send(AdapterCmd::Kill);
            }
        }
    }

    pub fn kill(&self, id: &str) -> Result<()> {
        let rt = self.get(id)?;
        self.revoke_desktop(id);
        if let Some(tx) = self.running_tx(&rt) {
            let _ = tx.send(AdapterCmd::Kill);
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.delete_with_opts(id, false)
    }

    pub fn delete_with_opts(&self, id: &str, delete_profile: bool) -> Result<()> {
        // The id comes from the client and is later used in ticket/upload paths and remove_dir_all: only handle sessions that really exist
        let rt = self.get(id)?;
        rt.deleted.store(true, Ordering::Release);
        rt.turn.lock().unwrap().resume_token += 1;
        // Retire `rt.proc` immediately after setting `deleted` so any concurrent `launch_inner`
        // either sees `deleted == true` under `rt.proc` or has its newly installed channel retired and killed.
        if let Some(tx) = rt.proc.lock().unwrap().retire_cmd() {
            let _ = tx.send(AdapterCmd::Kill);
        }
        self.revoke_desktop(id);
        self.memories.remove_session(id);
        self.session_mcp.remove_session(id);
        self.review_mcp.remove_session(id);
        self.console_mcp.remove_session(id);
        self.collab.on_session_deleted(self, id);
        let (bot_link, session_cwd, session_wt, session_collab, browser_meta) = {
            let i = rt.info.lock().unwrap();
            (
                i.bot.clone(),
                i.cwd.clone(),
                i.worktree.clone(),
                i.collab.clone(),
                i.browser.clone(),
            )
        };
        // First delete its terminals in the bottom terminal panel
        let snapshot: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let kids: Vec<String> = snapshot
            .into_iter()
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                (i.parent_id.as_deref() == Some(id)).then(|| i.id.clone())
            })
            .collect();
        for k in kids {
            let _ = self.delete(&k);
        }
        let _ = self.kill(id);
        // When the process isn't running (e.g. the daemon just restarted and hasn't reattached), the tmux session must be cleaned up too
        crate::tmux::kill(&crate::tmux::session_name(id));
        self.sessions.lock().unwrap().remove(id);
        self.bot_mcp.remove_session(id);
        self.clients.forget(id);
        {
            let _persist = rt.persist_lock.lock().unwrap();
            self.store.delete_session(id)?;
        }
        if safe_sid(id) {
            let _ = std::fs::remove_dir_all(uploads_dir(id));
            crate::gitops::delete_session_checkpoints(&session_cwd, id);
        }
        // Collaboration Worker worktrees are never auto-deleted on session/parent deletion;
        // explicit cleanup happens via `collab.cleanup` / `collab.close(cleanupWorktree=true)`.
        if session_collab.is_none() {
            if let Some(wt) = session_wt.filter(|w| !w.attached) {
                let wt_root = crate::gitops::worktree_root(&self.settings.read().unwrap());
                let wt_dir = crate::gitops::repo_root(Path::new(&session_cwd))
                    .unwrap_or_else(|| PathBuf::from(&session_cwd));
                let wt_canon = wt_dir.canonicalize().ok();
                let root_canon = wt_root.canonicalize().ok();
                let under_root = wt_canon
                    .as_ref()
                    .zip(root_canon.as_ref())
                    .is_some_and(|(d, r)| d.starts_with(r) && d != r);
                let others: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
                // Hidden workspace-shared bottom terminals must NOT block managed worktree cleanup or stay leaked
                // once the last real top-level or collab Worker session in that worktree is deleted.
                let other_cwds: Vec<String> = others
                    .into_iter()
                    .filter_map(|other| {
                        let oi = other.info.lock().unwrap();
                        if oi.workspace_dir.is_some() || (oi.parent_id.is_some() && oi.collab.is_none()) {
                            None
                        } else {
                            Some(oi.cwd.clone())
                        }
                    })
                    .collect();
                let still_in_use = wt_canon.as_ref().is_some_and(|d| {
                    other_cwds.iter().any(|oc| {
                        let op = crate::paths::expand(oc);
                        let oc_canon = op.canonicalize().unwrap_or(op);
                        oc_canon == *d || oc_canon.starts_with(d)
                    })
                });
                if under_root && !still_in_use {
                    let wt_remove_path = wt_dir.to_string_lossy().into_owned();
                    // Always clean up hidden shared terminals for this managed worktree once no chat/files session remains
                    self.delete_workspace_terminals(&wt_remove_path);
                    if crate::gitops::worktree_is_clean_and_merged(&session_cwd, &wt) {
                        crate::worktree_config::run_trusted_archive_hook_if_any(&wt.repo_root, &wt_remove_path, None);
                        if crate::gitops::worktree_remove(&wt_root, &wt_remove_path, true, true).is_err() {
                            std::thread::spawn(move || {
                                let _ = crate::gitops::worktree_remove_best_effort(&wt_root, &wt_remove_path, true, true);
                            });
                        }
                    }
                }
            }
        }
        if let Some(bot) = bot_link {
            let safe = |s: &str| !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            let same_dir = |a: &str, b: &std::path::Path| norm_cwd(a) == norm_cwd(&b.to_string_lossy());
            let remove_dir_with_retry = |target: std::path::PathBuf, parent_if_empty: Option<std::path::PathBuf>| {
                let try_rm = |t: &std::path::Path, p: Option<&std::path::Path>| -> bool {
                    let ok = !t.exists() || std::fs::remove_dir_all(t).is_ok();
                    if ok {
                        if let Some(parent) = p {
                            let _ = std::fs::remove_dir(parent);
                        }
                    }
                    ok
                };
                if !try_rm(&target, parent_if_empty.as_deref()) {
                    std::thread::spawn(move || {
                        for ms in [200u64, 500, 1000, 2000] {
                            std::thread::sleep(std::time::Duration::from_millis(ms));
                            if try_rm(&target, parent_if_empty.as_deref()) {
                                break;
                            }
                        }
                    });
                }
            };
            let cur = std::path::Path::new(&session_cwd);
            if bot.role == "task" {
                if let Some(tid) = bot.task_id.as_deref().filter(|t| safe(&bot.bot_id) && safe(t)) {
                    let p1 = crate::paths::expand(&format!("~/.yi-console/bots/{}/tasks/{tid}", bot.bot_id));
                    let p2 = crate::paths::base_dir().join("bots").join(&bot.bot_id).join("tasks").join(tid);
                    if same_dir(&session_cwd, &p1) || same_dir(&session_cwd, &p2) {
                        remove_dir_with_retry(cur.to_path_buf(), cur.parent().map(|p| p.to_path_buf()));
                    }
                }
            } else if bot.role == "bot" && safe(&bot.bot_id) {
                let p1 = crate::paths::expand(&format!("~/.yi-console/bots/{}", bot.bot_id));
                let p2 = crate::paths::base_dir().join("bots").join(&bot.bot_id);
                if same_dir(&session_cwd, &p1) || same_dir(&session_cwd, &p2) {
                    let target = cur.to_path_buf();
                    let try_bot_rm = |t: &std::path::Path| -> bool {
                        if !t.exists() {
                            return true;
                        }
                        let has_tasks = std::fs::read_dir(t.join("tasks")).ok().is_some_and(|mut d| d.next().is_some());
                        !has_tasks && std::fs::remove_dir_all(t).is_ok()
                    };
                    if !try_bot_rm(&target) {
                        std::thread::spawn(move || {
                            for ms in [200u64, 500, 1000, 2000] {
                                std::thread::sleep(std::time::Duration::from_millis(ms));
                                if try_bot_rm(&target) {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
        }
        self.publish(
            None,
            methods::EV_SESSION_REMOVED,
            json!({ "sessionId": id }),
        );
        if let Some(meta) = browser_meta {
            if delete_profile || !meta.persist {
                let still_referenced = self.is_profile_referenced_excluding(&meta.profile_id, Some(id));
                if !still_referenced {
                    let _ = self.store.delete_browser_profile(&meta.profile_id);
                    self.browsers.evict_and_remove_profile_dir(&meta.profile_id);
                }
            }
        } else {
            let sid_dl = id.to_string();
            std::thread::spawn(move || crate::browser::remove_downloads_dir(&sid_dl));
        }
        Ok(())
    }

    /// Retire any idle child process and wait briefly for it to close so directory handles are released (e.g. on Windows)
    pub(super) fn retire_idle_process(&self, id: &str, rt: &Arc<SessionRt>, mode: SessionMode) -> bool {
        let tx = rt.proc.lock().unwrap().retire_cmd();
        let had_proc = tx.is_some();
        if let Some(tx) = tx {
            let _ = tx.send(AdapterCmd::Kill);
            for _ in 0..10 {
                if tx.is_closed() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        if mode == SessionMode::Terminal {
            crate::tmux::kill(&crate::tmux::session_name(id));
        }
        had_proc
    }

    pub fn rename(self: &Arc<Self>, id: &str, title: &str) -> Result<()> {
        let rt = self.get(id)?;
        let non_empty = !title.trim().is_empty();
        let Some(info) = self.persist_info(&rt, |i| {
            i.title = title.to_string();
            i.title_auto = false;
            if non_empty {
                rt.title_auto.store(false, Ordering::Release);
                rt.title_naming_hint_sent.store(true, Ordering::Release);
            }
            true
        })? else {
            return Ok(());
        };
        if info.worktree.as_ref().is_some_and(|w| w.temporary_branch) && non_empty {
            self.maybe_auto_rename_worktree(id, title);
        }
        Ok(())
    }

    /// Remember the client's UI language for the continue message
    pub fn set_ui_lang(&self, lang: &str) -> Result<()> {
        self.set_ui_lang_with(lang, crate::settings::save)
    }

    pub(super) fn set_ui_lang_with(&self, lang: &str, save: impl FnOnce(&DaemonSettings) -> Result<()>) -> Result<()> {
        if !matches!(lang, "zh" | "en") {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "settings.unknownLang",
                format!("Unknown language: {lang}"),
            )
            .param("lang", lang)
            .into());
        }
        let _guard = self.settings_write.lock().unwrap();
        let mut next = self.settings.read().unwrap().clone();
        if next.ui_lang.as_deref() != Some(lang) {
            next.ui_lang = Some(lang.to_string());
            save(&next)?;
            *self.settings.write().unwrap() = next;
        }
        Ok(())
    }

    /// Validate, persist, and commit a settings update atomically with respect to concurrent settings/language writes.
    pub fn update_settings(&self, p: Value) -> Result<(DaemonSettings, DaemonSettings)> {
        self.update_settings_with(p, crate::settings::save)
    }

    pub(super) fn update_settings_with(
        &self,
        p: Value,
        save: impl FnOnce(&DaemonSettings) -> Result<()>,
    ) -> Result<(DaemonSettings, DaemonSettings)> {
        let _guard = self.settings_write.lock().unwrap();
        let old = self.settings.read().unwrap().clone();
        let mut new: DaemonSettings = serde_json::from_value(p.clone())?;
        let has_agents = p.get("agents").is_some();
        let has_tools = p.get("tools").is_some();
        match (has_agents, has_tools) {
            (false, false) => {
                new.agents = old.agents.clone();
                new.tools = old.tools.clone();
            }
            (true, false) => {
                new.tools = new.agents.clone();
            }
            (false, true) => {
                new.agents = new.tools.clone();
            }
            (true, true) => {
                if new.agents != old.agents {
                    new.tools = new.agents.clone();
                } else if new.tools != old.tools {
                    new.agents = new.tools.clone();
                } else {
                    new.sync_agent_tool_mirrors();
                }
            }
        }
        if p.get("mcpServers").is_none() {
            new.mcp_servers = old.mcp_servers.clone();
        } else if let Some(raw_servers) = p.get("mcpServers").and_then(Value::as_array) {
            for (srv, raw) in new.mcp_servers.iter_mut().zip(raw_servers.iter()) {
                let old_srv = old.mcp_servers.iter().find(|s| s.name == srv.name);
                srv.reconcile_selection(
                    old_srv,
                    raw.get("agents").is_some(),
                    raw.get("tools").is_some(),
                );
            }
        }
        if p.get("acpAgents").is_none() {
            new.acp_agents = old.acp_agents.clone();
        }
        if p.get("memory").is_none() {
            new.memory = old.memory.clone();
        }
        if p.get("consoleMcp").is_none() {
            new.console_mcp = old.console_mcp.clone();
        } else if p["consoleMcp"].get("external").is_none() {
            new.console_mcp.external = old.console_mcp.external.clone();
        }
        // Normalize and validate registered external MCP principals
        let mut seen_ext_ids = std::collections::HashSet::new();
        for principal in &mut new.console_mcp.external.principals {
            principal.id = principal.id.trim().to_ascii_lowercase();
            if !crate::capabilities::policy::is_valid_principal_slug(&principal.id) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "console.invalidExternalPrincipalId",
                    format!(
                        "Invalid external MCP principal ID `{}` (expected lowercase letters, digits, '_' or '-', 1..=64 chars)",
                        principal.id
                    ),
                )
                .param("id", principal.id.clone())
                .into());
            }
            if !seen_ext_ids.insert(principal.id.clone()) {
                return Err(AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "console.duplicateExternalPrincipalId",
                    format!("Duplicate external MCP principal ID: {}", principal.id),
                )
                .param("id", principal.id.clone())
                .into());
            }
            principal.allowed_roots.retain(|r| !r.trim().is_empty());
        }
        new.console_mcp.external.allowed_roots.retain(|r| !r.trim().is_empty());
        if p.get("uiLang").is_none() {
            new.ui_lang = old.ui_lang.clone();
        }
        if p.get("autoResumeMaxHits").is_none() {
            new.auto_resume_max_hits = old.auto_resume_max_hits;
        }
        new.memory.write_policy = new.memory.normalized_policy().into();
        crate::mcp::keep_secrets(&mut new, &old)?;
        crate::mcp::validate(&new)?;
        crate::acp_agents::keep_secrets(&mut new, &old)?;
        crate::acp_agents::validate(&new)?;
        save(&new)?;
        *self.settings.write().unwrap() = new.clone();
        Ok((old, new))
    }

    /// The turn cut off by a restart is being dealt with (a message goes out, or the user dismissed it)
    pub(super) fn clear_interrupted(&self, rt: &SessionRt) {
        self.persist_info_best_effort(rt, |i| {
            if !i.restart_interrupted {
                return false;
            }
            i.restart_interrupted = false;
            true
        });
    }

    /// `session.interrupted`: continue sends the "finish what was cut off" message (queued messages follow after that
    /// turn, unless the queue is held); dismiss only drops the flag
    pub fn interrupted_action(self: &Arc<Self>, id: &str, action: &str) -> Result<()> {
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        if !info.restart_interrupted {
            return Err(AppError::i18n(
                "session.noRestartInterruptedTurn",
                "This session has no turn interrupted by a restart",
            )
            .into());
        }
        match action {
            "continue" => self.send(id, &self.restart_continue_text(&info), vec![], false, None),
            "dismiss" => {
                self.clear_interrupted(&rt);
                Ok(())
            }
            _ => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.unknownAction",
                format!("Unknown action: {action}"),
            )
            .param("action", action)
            .into()),
        }
    }
}

pub(super) fn count_users(evs: &[EventBody]) -> usize {
    evs.iter().filter(|e| matches!(e, EventBody::UserMessage { .. })).count()
}

/// Skip the first skip user messages (with their replies) and return the events after them
pub(super) fn after_users(evs: Vec<EventBody>, skip: usize) -> Vec<EventBody> {
    let mut seen = 0;
    evs.into_iter()
        .filter(|e| {
            if matches!(e, EventBody::UserMessage { .. }) {
                seen += 1;
            }
            seen > skip
        })
        .collect()
}
