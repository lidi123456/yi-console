use super::*;

/// Extract the leading `/<command>` token when `text` starts with a slash command (not a Unix path like `/etc/hosts` or `//` comment).
pub(crate) fn leading_slash_token(text: &str) -> Option<&str> {
    let tok = text.trim_start().split_whitespace().next()?;
    let name = tok.strip_prefix('/')?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// Session lifecycle / context reset slash commands that never start a normal work turn.
pub(crate) fn is_always_control_slash(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "compact" | "clear" | "reset" | "new" | "exit" | "quit"
    )
}

/// Built-in CLI meta / configuration / inspection slash commands (skipped for naming & checkpoints unless registered as a skill).
pub(crate) fn is_meta_control_slash(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "help"
            | "status"
            | "cost"
            | "usage"
            | "context"
            | "stats"
            | "model"
            | "models"
            | "config"
            | "settings"
            | "permissions"
            | "mcp"
            | "login"
            | "logout"
            | "auth"
            | "doctor"
            | "version"
            | "about"
            | "bug"
            | "feedback"
            | "memory"
            | "export"
            | "copy"
            | "rewind"
            | "resume"
            | "fork"
            | "rename"
            | "vim"
            | "theme"
            | "ide"
            | "fast"
            | "effort"
            | "mode"
            | "think"
            | "todos"
            | "tasks"
            | "bashes"
            | "agents"
            | "hooks"
            | "plugins"
            | "skills"
            | "tools"
            | "commands"
            | "terminal-setup"
            | "release-notes"
            | "privacy-settings"
            | "upgrade"
            | "add-dir"
            | "allowed-tools"
            | "approved-tools"
            | "color"
            | "keybindings"
            | "output-style"
            | "sandbox"
            | "voice"
    )
}

pub(super) fn is_control_slash_text(text: &str) -> bool {
    leading_slash_token(text).is_some_and(|name| is_always_control_slash(name) || is_meta_control_slash(name))
}

/// Normalized prompt text passed to `supports_mid_turn_steer`.
/// Internal Yi Console slash commands expand into `<yi-cmd ...>` (byte 0 is `<`, not `/`),
/// so probing with `"<yi-cmd>"` avoids false rejection when the raw input or its body starts with `/`.
fn steer_probe_text<'a>(info: &SessionInfo, text: &'a str) -> &'a str {
    if info.mode == SessionMode::Structured
        && crate::console_mcp::commands::match_command(text).is_some()
    {
        "<yi-cmd>"
    } else {
        text
    }
}

/// Whether a message sent while the session is busy can be delivered immediately to the running
/// adapter (mid-turn steer, read at the next tool call / model step) instead of waiting in the hub queue.
pub(super) fn supports_mid_turn_steer(
    hub: &Hub,
    info: &SessionInfo,
    text: &str,
    has_images: bool,
) -> bool {
    let settings = hub.settings.read().unwrap().clone();
    hub.agents
        .resolve_session(info, &settings)
        .is_some_and(|agent| agent.supports_mid_turn_steer(info.status, text, has_images))
}

impl Hub {
    /// Validate and match a Yi Console internal slash command (Structured chat mode only).
    /// Returns `Ok(None)` for regular prompts and terminal mode, `Ok(Some((cmd, body)))` when
    /// authorized, or `Err(AppError)` when the user invoked a registered command without permission.
    pub(super) fn check_console_slash_command(
        &self,
        info: &SessionInfo,
        text: &str,
    ) -> Result<Option<(&'static crate::console_mcp::commands::ConsoleSlashCommand, String)>> {
        if info.mode != SessionMode::Structured {
            return Ok(None);
        }
        let Some((cmd, body)) = crate::console_mcp::commands::match_command(text) else {
            return Ok(None);
        };
        if let Err(reason) = crate::console_mcp::commands::authorize_command(self, info, cmd) {
            let cmd_label = format!("/{}", cmd.name);
            return Err(AppError::coded(
                error_codes::FORBIDDEN,
                "console.slashUnavailable",
                format!("Command `{cmd_label}` is unavailable in this session: {reason}"),
            )
            .param("command", cmd_label)
            .param("reason", reason)
            .into());
        }
        Ok(Some((cmd, body.to_string())))
    }

    /// Send a user message; resumes automatically if the process has exited.
    /// With `queue` true and the turn still running: Claude, Codex, Antigravity, Qoder, CodeBuddy,
    /// and Kiro (plain text, non-slash, not waiting on permission) receive it directly and read it
    /// at their next tool call / step; Cursor and ineligible cases queue in the hub until turn end.
    pub fn send(
        self: &Arc<Self>,
        id: &str,
        text: &str,
        images: Vec<IncomingImage>,
        queue: bool,
        origin: Option<String>,
    ) -> Result<()> {
        self.send_with_reads(id, text, images, queue, origin, vec![])
    }

    /// `send` with the sessions the message references (`readSessions`): see `Queued::reads`
    pub fn send_with_reads(
        self: &Arc<Self>,
        id: &str,
        text: &str,
        images: Vec<IncomingImage>,
        queue: bool,
        origin: Option<String>,
        reads: Vec<String>,
    ) -> Result<()> {
        self.send_with_delivery(id, text, images, queue, SendDelivery::Auto, origin, reads, false)
    }

    /// `send_with_reads` with explicit delivery policy (`Auto` / `Queue` / `Steer`).
    #[allow(clippy::too_many_arguments)]
    pub fn send_with_delivery(
        self: &Arc<Self>,
        id: &str,
        text: &str,
        images: Vec<IncomingImage>,
        queue: bool,
        delivery: SendDelivery,
        origin: Option<String>,
        reads: Vec<String>,
        human_takeover: bool,
    ) -> Result<()> {
        let rt = self.get(id)?;
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        {
            let info = rt.info.lock().unwrap();
            if !info.tool.has_process() {
                return Err(AppError::unsupported("session.filesNoMessages", "Files sessions cannot send messages").into());
            }
            if info.mode == SessionMode::Terminal && !images.is_empty() {
                return Err(AppError::unsupported("session.terminalNoImages", "Terminal mode does not support sending images").into());
            }
        }
        // Validate and save images first, so a failure doesn't start the process
        let (refs, prompt_images) = self.save_images(id, images)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        self.send_with_delivery_locked(
            &rt,
            text,
            refs,
            prompt_images,
            queue,
            delivery,
            origin,
            reads,
            human_takeover,
        )
    }

    /// Deliver or enqueue a message while the caller already holds `rt.delivery_lock`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_with_delivery_locked(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        text: &str,
        refs: Vec<ImageRef>,
        prompt_images: Vec<PromptImage>,
        queue: bool,
        delivery: SendDelivery,
        origin: Option<String>,
        reads: Vec<String>,
        human_takeover: bool,
    ) -> Result<()> {
        let id_owned = rt.info.lock().unwrap().id.clone();
        let id = id_owned.as_str();
        if let Some(err) = rt.busy_transition_error() {
            self.remove_images(id, &refs);
            return Err(err.into());
        }
        let info = rt.info.lock().unwrap().clone();
        if !info.tool.has_process() {
            self.remove_images(id, &refs);
            return Err(AppError::unsupported("session.filesNoMessages", "Files sessions cannot send messages").into());
        }
        if info.mode == SessionMode::Terminal && !refs.is_empty() {
            self.remove_images(id, &refs);
            return Err(AppError::unsupported("session.terminalNoImages", "Terminal mode does not support sending images").into());
        }
        // Pre-queue validation for internal Yi Console slash commands (Structured mode only):
        // unauthorized commands fail immediately instead of entering the queue and stalling on dequeue.
        if let Err(e) = self.check_console_slash_command(&info, text) {
            self.remove_images(id, &refs);
            return Err(e);
        }
        // The user carried on by hand: cancel any armed automatic continue and invalidate any in-flight quota probe.
        self.cancel_resume(id, "manual");
        self.clear_auto_resume_paused_and_tripped(id);
        self.desktop.resume_if_paused(id);
        self.browsers.resume_if_paused(id);
        let busy = matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
            || (info.status == SessionStatus::Starting
                && info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()));
        let settings_snap = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve_session(&info, &settings_snap) {
            if let Err(e) = agent.pre_send_check(self, &info) {
                self.remove_images(id, &refs);
                return Err(e);
            }
        } else if let Some(aid) = info.agent_id() {
            self.remove_images(id, &refs);
            if let Some(slug) = aid.custom_acp_slug() {
                let display = info.acp_agent_name.as_deref().unwrap_or(slug);
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "acp.agentNotFound",
                    format!("Custom ACP agent not found: {display}"),
                )
                .param("name", display)
                .into());
            }
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "session.unknownTool",
                format!("AI agent is not registered or was removed: {}", aid.as_str()),
            )
            .param("tool", aid.as_str())
            .into());
        }
        if !busy && info.mode == SessionMode::Structured && self.running_tx(rt).is_some() {
            // Turning computer use off reloads the tool here without its MCP entry.
            let desktop = info.computer_use && self.desktop.mcp_config(id).is_some();
            let resolved = info
                .agent_id()
                .and_then(|aid| self.accounts.resolve(&aid, info.account_id.as_deref()));
            let expected = self.session_launch_fingerprint(&self.settings.read().unwrap(), &info, desktop, resolved.as_ref());
            if rt.proc.lock().unwrap().mcp_fingerprint != expected {
                if let Err(e) = self.relaunch(rt) {
                    self.remove_images(id, &refs);
                    return Err(e);
                }
            }
        }
        // If the process must restart or migrate into a worktree at turn end, messages the tool hasn't read would be lost, so queue in that case too
        let queue_empty = rt.queue.lock().unwrap().is_empty();
        let restart_pending = rt.proc.lock().unwrap().restart_pending;
        let pending_worktree = rt.turn.lock().unwrap().pending_enter_worktree.is_some();
        let can_steer = supports_mid_turn_steer(self, &info, steer_probe_text(&info, text), !refs.is_empty())
            && !restart_pending
            && !pending_worktree;
        let steer = match delivery {
            SendDelivery::Queue => false,
            SendDelivery::Steer => can_steer,
            SendDelivery::Auto => can_steer && queue_empty,
        };
        if queue && busy && !steer && info.mode == SessionMode::Structured && self.running_tx(rt).is_some() {
            rt.queue.lock().unwrap().push_back(Queued {
                id: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
                text: text.to_string(),
                images: refs,
                now: false,
                origin,
                reads,
                human_takeover,
                schedule_id: None,
            });
            self.sync_queue(rt);
            return Ok(());
        }
        self.deliver_with_reads_tracked(rt, &info, text, refs, prompt_images, origin, &reads, human_takeover)
            .map_err(DeliverError::into_anyhow)
    }

    /// Dedicated delivery path for daemon-triggered scheduled tasks (`SessionScheduler`).
    ///
    /// Runs atomically under `rt.delivery_lock`, never cancels `auto_resume` or unpauses
    /// user-paused desktop/browser controls, respects `queue_paused` / `restart_interrupted` /
    /// `background_tasks` / `watch_active`, deduplicates queued triggers by `schedule_id`,
    /// and returns an explicit outcome (`Sent | Queued | Skipped | Failed`).
    pub fn deliver_scheduled(
        self: &Arc<Self>,
        id: &str,
        schedule_id: &str,
        text: &str,
        overlap_policy: ScheduleOverlapPolicy,
    ) -> crate::scheduler::ScheduledDeliverOutcome {
        use crate::scheduler::{ScheduledDeliverOutcome, SCHEDULE_ORIGIN};

        let Ok(rt) = self.get(id) else {
            return ScheduledDeliverOutcome::Skipped("session_not_found".into());
        };
        if rt.busy_transition_error().is_some() {
            return ScheduledDeliverOutcome::Skipped("busy_transition".into());
        }
        let _delivery = rt.delivery_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return ScheduledDeliverOutcome::Skipped("session_not_found".into());
        }
        if rt.busy_transition_error().is_some() {
            return ScheduledDeliverOutcome::Skipped("busy_transition".into());
        }
        let info = rt.info.lock().unwrap().clone();
        if !info.tool.has_process()
            || info.tool == ToolKind::Shell
            || info.parent_id.is_some()
            || info.side_chat
            || info.workspace_dir.is_some()
            || info.review.is_some()
            || info.collab.is_some()
        {
            return ScheduledDeliverOutcome::Skipped("session_unsupported".into());
        }
        if info.bot.is_some() {
            return ScheduledDeliverOutcome::Skipped("adopted_by_bot".into());
        }
        if info.mode != SessionMode::Structured {
            return ScheduledDeliverOutcome::Skipped("terminal_mode".into());
        }
        if info.auto_resume.is_some() || info.auto_resume_paused.is_some() {
            return ScheduledDeliverOutcome::Skipped("rate_limited".into());
        }

        let settings_snap = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve_session(&info, &settings_snap) {
            if let Err(e) = agent.pre_send_check(self, &info) {
                return ScheduledDeliverOutcome::Failed(e.to_string());
            }
        } else if let Some(aid) = info.agent_id() {
            return ScheduledDeliverOutcome::Failed(format!(
                "AI agent is not registered or was removed: {}",
                aid.as_str()
            ));
        }

        let queue_non_empty = !rt.queue.lock().unwrap().is_empty();
        let busy = matches!(
            info.status,
            SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting
        ) || info.restart_interrupted
            || info.queue_paused.is_some()
            || !info.background_tasks.is_empty()
            || rt.watch_active.load(Ordering::Relaxed)
            || queue_non_empty;

        if busy {
            if overlap_policy == ScheduleOverlapPolicy::Skip {
                return ScheduledDeliverOutcome::Skipped("session_busy".into());
            }
            {
                let mut q = rt.queue.lock().unwrap();
                if q.iter().any(|x| x.schedule_id.as_deref() == Some(schedule_id)) {
                    return ScheduledDeliverOutcome::Skipped("already_queued".into());
                }
                q.push_back(Queued {
                    id: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
                    text: text.to_string(),
                    images: vec![],
                    now: false,
                    origin: Some(SCHEDULE_ORIGIN.into()),
                    reads: vec![],
                    human_takeover: false,
                    schedule_id: Some(schedule_id.to_string()),
                });
            }
            self.sync_queue(&rt);
            return ScheduledDeliverOutcome::Queued;
        }

        if self.running_tx(&rt).is_some() {
            let desktop = info.computer_use && self.desktop.mcp_config(id).is_some();
            let resolved = info
                .agent_id()
                .and_then(|aid| self.accounts.resolve(&aid, info.account_id.as_deref()));
            let expected = self.session_launch_fingerprint(&settings_snap, &info, desktop, resolved.as_ref());
            if rt.proc.lock().unwrap().mcp_fingerprint != expected {
                if let Err(e) = self.relaunch(&rt) {
                    return ScheduledDeliverOutcome::Failed(e.to_string());
                }
            }
        }

        match self.deliver_with_reads_tracked(
            &rt,
            &info,
            text,
            vec![],
            vec![],
            Some(SCHEDULE_ORIGIN.into()),
            &[],
            false,
        ) {
            Ok(()) => ScheduledDeliverOutcome::Sent,
            Err(e) => ScheduledDeliverOutcome::Failed(e.into_anyhow().to_string()),
        }
    }

    /// Grant the referenced sessions, deliver, and take back only the grants this call added if delivery fails.
    /// A target that no longer exists (or can't be granted) is skipped; the message still goes out
    #[allow(clippy::too_many_arguments)]
    fn deliver_with_reads_tracked(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        info: &SessionInfo,
        text: &str,
        refs: Vec<ImageRef>,
        prompt_images: Vec<PromptImage>,
        origin: Option<String>,
        reads: &[String],
        human_takeover: bool,
    ) -> std::result::Result<(), DeliverError> {
        let mut added = vec![];
        for t in reads {
            if self.store.has_session_read(&info.id, t).unwrap_or(false) {
                continue;
            }
            match crate::session_mcp::grant(self, &info.id, t) {
                Ok(()) => added.push(t.clone()),
                Err(e) => crate::warn!("failed to grant session read access {} -> {t}: {e}", info.id),
            }
        }
        let r = self.deliver_tracked(rt, info, text, refs, prompt_images, origin, human_takeover);
        if r.is_err() {
            for t in &added {
                let _ = self.store.revoke_session_read(&info.id, t);
            }
        }
        r
    }

    fn requeue_front_locked(&self, rt: &SessionRt, item: Queued, pause_why: Option<&str>) {
        if rt.clearing.load(Ordering::Acquire)
            || rt.transitioning.load(Ordering::Acquire)
            || rt.deleted.load(Ordering::Acquire)
        {
            return;
        }
        rt.queue.lock().unwrap().push_front(Queued { now: false, ..item });
        if let Some(why) = pause_why {
            self.set_queue_paused(rt, Some(why));
        }
        self.sync_queue(rt);
    }

    /// Deliver a popped queued item while holding `rt.delivery_lock`.
    pub(super) fn send_queued_locked(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        item: Queued,
        pause_on_error: Option<&str>,
    ) -> Result<()> {
        if let Some(err) = rt.busy_transition_error() {
            self.requeue_front_locked(rt, item, pause_on_error);
            return Err(err.into());
        }
        let id = rt.info.lock().unwrap().id.clone();
        let prompt_images = match self.load_images(&id, &item.images) {
            Ok(imgs) => imgs,
            Err(e) => {
                self.requeue_front_locked(rt, item, pause_on_error);
                return Err(e);
            }
        };
        let is_scheduled = item.origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN);
        let info = rt.info.lock().unwrap().clone();
        if is_scheduled {
            if info.auto_resume.is_some() || info.auto_resume_paused.is_some() {
                // Preserve the popped scheduled trigger at the front of the queue instead of dropping it
                // while rate-limit auto-resume is active/paused.
                self.requeue_front_locked(rt, item, None);
                return Err(AppError::busy(
                    "schedule.rateLimited",
                    "Session is waiting on a usage-limit reset; queued scheduled message stays held",
                )
                .into());
            }
            if info.mode != SessionMode::Structured || info.bot.is_some() {
                return Ok(());
            }
        } else {
            self.cancel_resume(&id, "manual");
            self.clear_auto_resume_paused_and_tripped(&id);
        }
        match self.deliver_with_reads_tracked(
            rt,
            &info,
            &item.text,
            item.images.clone(),
            prompt_images,
            item.origin.clone(),
            &item.reads,
            item.human_takeover,
        ) {
            Ok(()) => Ok(()),
            Err(DeliverError::BeforeCommit(e)) => {
                self.requeue_front_locked(rt, item, pause_on_error);
                Err(e)
            }
            Err(DeliverError::AfterCommit(e)) => {
                if let Some(why) = pause_on_error {
                    self.set_queue_paused(rt, Some(why));
                }
                Err(e)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn send_queued(self: &Arc<Self>, id: &str, item: Queued) -> Result<()> {
        let rt = self.get(id)?;
        let _delivery = rt.delivery_lock.lock().unwrap();
        self.send_queued_locked(&rt, item, None)
    }

    #[cfg(test)]
    pub(super) fn deliver(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        info: &SessionInfo,
        text: &str,
        refs: Vec<ImageRef>,
        prompt_images: Vec<PromptImage>,
        origin: Option<String>,
    ) -> Result<()> {
        self.deliver_tracked(rt, info, text, refs, prompt_images, origin, false)
            .map_err(DeliverError::into_anyhow)
    }

    /// Hand a message to the tool, starting its process if it has exited
    #[allow(clippy::too_many_arguments)]
    fn deliver_tracked(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        info: &SessionInfo,
        text: &str,
        refs: Vec<ImageRef>,
        prompt_images: Vec<PromptImage>,
        origin: Option<String>,
        human_takeover: bool,
    ) -> std::result::Result<(), DeliverError> {
        let id = info.id.as_str();
        let console_cmd = self
            .check_console_slash_command(info, text)
            .map_err(DeliverError::BeforeCommit)?;
        let settings_snap = self.settings.read().unwrap().clone();
        let slash = if console_cmd.is_some() {
            // Internal Yi Console slash commands expand into a `<yi-cmd>` prompt (byte 0 is `<`, not `/`),
            // so they must bypass native CLI slash classification and keep checkpoints/handoffs/naming intact.
            crate::agents::SlashDecision {
                is_control_slash: false,
                defer_handoff: false,
                allow_handoff_on_compact: false,
            }
        } else if let Some(agent) = self.agents.resolve_session(info, &settings_snap) {
            let is_skill = self.is_skill_invocation(rt, info, text);
            agent.classify_slash_input(text, is_skill)
        } else {
            crate::agents::SlashDecision {
                is_control_slash: false,
                defer_handoff: false,
                allow_handoff_on_compact: false,
            }
        };
        let is_control_slash = slash.is_control_slash;
        let defer_handoff = slash.defer_handoff;
        let will_start_turn = info.mode == SessionMode::Structured
            && rt.info.lock().unwrap().turn.as_ref().map_or(true, |t| t.ended_at.is_some());

        let mut tx = match self.running_tx(rt) {
            Some(tx) => tx,
            None => {
                let replay = self.needs_history_replay(info);
                let spec = self.spec_for(info, replay, 120, 32).map_err(DeliverError::BeforeCommit)?;
                self.launch_if_stopped(rt, spec).map_err(DeliverError::BeforeCommit)?
            }
        };

        // Capture the hidden pre-turn git snapshot BEFORE committing UserMessage/turn so failures leave turn & event log clean.
        let track_ckpt = !is_control_slash
            && info.mode == SessionMode::Structured
            && info.tool.has_process()
            && info.tool != ToolKind::Shell
            && info.parent_id.is_none()
            && safe_sid(id);
        let pre_ckpt = if track_ckpt && will_start_turn {
            let last = rt.info.lock().unwrap().checkpoints.last().map(|c| c.turn).unwrap_or(0);
            let (turn, ref_seq) = {
                let mut turn_rt = rt.turn.lock().unwrap();
                let turn = last.max(turn_rt.next_checkpoint_turn).saturating_add(1);
                turn_rt.next_checkpoint_ref = turn_rt.next_checkpoint_ref.saturating_add(1);
                (turn, turn_rt.next_checkpoint_ref)
            };
            let base_ref = format!("{}{id}/t{turn}-{ref_seq}-base", crate::gitops::CHECKPOINT_PREFIX);
            let wt_key = super::emit::checkpoint_worktree_key(&info.cwd);
            match crate::gitops::capture_checkpoint(&info.cwd, &base_ref) {
                Ok(Some(base_tree)) => Some((turn, base_ref, base_tree, wt_key)),
                _ => None,
            }
        } else {
            None
        };
        let cleanup_pre_ckpt = |ckpt: &Option<(u32, String, String, String)>| {
            if let Some((_, base_ref, _, _)) = ckpt {
                crate::gitops::delete_ref(&info.cwd, base_ref);
            }
        };

        if tx.is_closed() {
            let spec = match self.spec_for(info, false, 120, 32) {
                Ok(s) => s,
                Err(e) => {
                    cleanup_pre_ckpt(&pre_ckpt);
                    return Err(DeliverError::BeforeCommit(e));
                }
            };
            tx = match self.launch_if_stopped(rt, spec) {
                Ok(tx2) => tx2,
                Err(e) => {
                    cleanup_pre_ckpt(&pre_ckpt);
                    return Err(DeliverError::BeforeCommit(e));
                }
            };
        }

        self.clear_interrupted(rt);
        if info.mode == SessionMode::Terminal {
            // Typed into the terminal by the pty adapter, held until the program has finished starting
            let prompt = Prompt { text: text.to_string(), images: vec![] };
            if tx.send(AdapterCmd::Send(prompt.clone())).is_err() {
                let spec = self.spec_for(info, false, 120, 32).map_err(DeliverError::BeforeCommit)?;
                let tx2 = self.launch_if_stopped(rt, spec).map_err(DeliverError::BeforeCommit)?;
                if tx2.send(AdapterCmd::Send(prompt)).is_err() {
                    return Err(DeliverError::BeforeCommit(
                        AppError::i18n("session.ended", "Session has ended").into(),
                    ));
                }
            }
            return Ok(());
        }

        // A slash command or native `/<skill>` must stay first for the tool to recognize it, so the hand-off waits for the next message.
        // Cursor's /compact is emulated in `acp.rs`, which folds the pending context into its summary
        if !defer_handoff && info.side_chat && info.review.is_none() {
            if let Some(pid) = info.parent_id.as_deref() {
                let need_digest = {
                    let mut turn_rt = rt.turn.lock().unwrap();
                    std::mem::take(&mut turn_rt.side_context_pending) && turn_rt.pending_handoff.is_none()
                };
                if need_digest {
                    let digest = self.side_context_digest(pid);
                    let mut turn_rt = rt.turn.lock().unwrap();
                    if turn_rt.pending_handoff.is_none() {
                        turn_rt.pending_handoff = Some(digest);
                    }
                }
            }
        }
        let handoff = if defer_handoff && !slash.allow_handoff_on_compact {
            None
        } else {
            rt.turn.lock().unwrap().pending_handoff.take()
        };
        let is_sys_continue = matches!(
            text,
            RESTART_CONTINUE_ZH
                | RESTART_CONTINUE_EN
                | CONTINUE_ZH
                | CONTINUE_EN
                | FAILOVER_CONTINUE_ZH
                | FAILOVER_CONTINUE_EN
                | SWITCH_CONTINUE_ZH
                | SWITCH_CONTINUE_EN
        );
        let is_schedule_origin = origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN);
        let mut sent_title_hint = false;
        let mut sent_branch_hint = false;
        let naming_hint = if !is_control_slash
            && !is_sys_continue
            && !is_schedule_origin
            && info.mode == SessionMode::Structured
            && (info.parent_id.is_none() || info.side_chat)
            && info.bot.is_none()
            && info.review.is_none()
            && self.session_supports_mcp(&info)
        {
            let settings = self.settings.read().unwrap().clone();
            let (live_wt, title_empty) = {
                let i = rt.info.lock().unwrap();
                (i.worktree.clone(), i.title.trim().is_empty())
            };
            let title_eligible = crate::gitops::effective_session_auto_rename(&settings)
                && crate::gitops::effective_allow_ai_session_rename(&settings)
                && (title_empty || rt.title_auto.load(Ordering::Acquire));
            let branch_wt = if !info.side_chat
                && info.parent_id.is_none()
                && crate::gitops::effective_worktree_naming_mode(&settings) == WorktreeNamingMode::Mcp
                && crate::gitops::effective_allow_ai_worktree_rename(&settings)
            {
                live_wt.filter(|w| w.temporary_branch && !w.attached)
            } else {
                None
            };
            let want_title = title_eligible && !rt.title_naming_hint_sent.swap(true, Ordering::AcqRel);
            let want_branch_wt = branch_wt.filter(|_| !rt.branch_naming_hint_sent.swap(true, Ordering::AcqRel));
            sent_title_hint = want_title;
            sent_branch_hint = want_branch_wt.is_some();

            match (want_title, want_branch_wt) {
                (true, Some(wt)) => {
                    let expected = serde_json::to_string(&wt.branch).unwrap_or_else(|_| "\"\"".into());
                    let title_rules = crate::gitops::effective_session_naming_prompt(&settings);
                    let branch_rules = crate::gitops::effective_worktree_naming_prompt(&settings);
                    Some(format!(
                        "<yi-session-naming>\nThis session does not have a title yet and is on a temporary placeholder Git worktree branch (`{}`). Early in this turn, call `yi_call` (in `yi_console`) once for each in parallel:\n1. `{{\"action\":\"session.rename\",\"args\":{{\"title\":\"<concise title>\",\"onlyIfAuto\":true}}}}`\n2. `{{\"action\":\"worktree.rename\",\"args\":{{\"branch\":\"<branch name>\",\"expectedBranch\":{expected},\"onlyIfTemporary\":true}}}}`\nDo not call them again unless the user explicitly asks to rename.\nTitle naming rules:\n{title_rules}\nBranch naming rules:\n{branch_rules}\n</yi-session-naming>",
                        wt.branch
                    ))
                }
                (true, None) => {
                    let title_rules = crate::gitops::effective_session_naming_prompt(&settings);
                    if info.side_chat && info.parent_id.is_some() {
                        Some(format!(
                            "<yi-session-naming>\nThis side chat does not have a title yet. Early in this turn, call `yi_call` (in `yi_console`) once with `{{\"action\":\"session.rename\",\"args\":{{\"title\":\"<concise title>\",\"onlyIfAuto\":true}}}}` to name this side chat based on the user's request in this turn (not the parent session). Do not call it again unless the user explicitly asks to rename.\nTitle naming rules:\n{title_rules}\n</yi-session-naming>"
                        ))
                    } else {
                        Some(format!(
                            "<yi-session-naming>\nThis session does not have a title yet. Early in this turn, call `yi_call` (in `yi_console`) once with `{{\"action\":\"session.rename\",\"args\":{{\"title\":\"<concise title>\",\"onlyIfAuto\":true}}}}` to name the session. Do not call it again unless the user explicitly asks to rename.\nTitle naming rules:\n{title_rules}\n</yi-session-naming>"
                        ))
                    }
                }
                (false, Some(wt)) => {
                    let expected = serde_json::to_string(&wt.branch).unwrap_or_else(|_| "\"\"".into());
                    let branch_rules = crate::gitops::effective_worktree_naming_prompt(&settings);
                    Some(format!(
                        "<yi-session-naming>\nThis session is on a temporary placeholder Git worktree branch (`{}`). Early in this turn, call `yi_call` (in `yi_console`) once with `{{\"action\":\"worktree.rename\",\"args\":{{\"branch\":\"<branch name>\",\"expectedBranch\":{expected},\"onlyIfTemporary\":true}}}}` to name its branch. Do not call it again unless the user explicitly asks to rename.\nBranch naming rules:\n{branch_rules}\n</yi-session-naming>",
                        wt.branch
                    ))
                }
                (false, None) => None,
            }
        } else {
            None
        };
        let desktop_ctx = if !is_control_slash
            && !is_sys_continue
            && info.mode == SessionMode::Structured
            && info.computer_use
        {
            self.desktop.prompt_context_reminder(id, Some(text))
        } else {
            None
        };
        let schedule_ctx = if is_schedule_origin {
            crate::scheduler::parse_schedule_envelope(text)
                .map(|env| crate::scheduler::format_schedule_adapter_context(&env))
        } else {
            None
        };
        let mut prefix_parts: Vec<&str> = Vec::new();
        let mut suffix_parts: Vec<&str> = Vec::new();
        if let Some(ref h) = handoff {
            if !h.is_empty() {
                prefix_parts.push(h.as_str());
            }
        }
        if let Some(ref sc) = schedule_ctx {
            prefix_parts.push(sc.as_str());
        }
        if let Some(ref dc) = desktop_ctx {
            if defer_handoff {
                suffix_parts.push(dc.as_str());
            } else {
                prefix_parts.push(dc.as_str());
            }
        }
        if let Some(ref nh) = naming_hint {
            if defer_handoff {
                // Keep leading `/<cmd>` or `/<skill>` at byte 0 for native tool parsing while still delivering the naming hint on turn 1.
                suffix_parts.push(nh.as_str());
            } else {
                prefix_parts.push(nh.as_str());
            }
        }
        let expanded_cmd_text = console_cmd
            .as_ref()
            .map(|(cmd, body)| crate::console_mcp::commands::expand_command(info, cmd, body));
        let adapter_body = expanded_cmd_text.as_deref().unwrap_or(text);
        let adapter_text = if prefix_parts.is_empty() && suffix_parts.is_empty() {
            adapter_body.to_string()
        } else {
            let mut parts: Vec<&str> = Vec::with_capacity(prefix_parts.len() + 1 + suffix_parts.len());
            parts.extend(prefix_parts);
            parts.push(adapter_body);
            parts.extend(suffix_parts);
            parts.join("\n\n")
        };

        let commit = self.emit_user_message(id, text.to_string(), refs, origin, human_takeover);
        let user_seq = commit.seq;
        if user_seq == 0 {
            if handoff.is_some() {
                rt.turn.lock().unwrap().pending_handoff = handoff;
            }
            if sent_title_hint {
                rt.title_naming_hint_sent.store(false, Ordering::Release);
            }
            if sent_branch_hint {
                rt.branch_naming_hint_sent.store(false, Ordering::Release);
            }
            cleanup_pre_ckpt(&pre_ckpt);
            return Err(DeliverError::BeforeCommit(
                AppError::i18n("session.writeMessageFailed", "Failed to write session message").into(),
            ));
        }

        let installed_ckpt = if let Some((turn, base_ref, base_tree, worktree_key)) = pre_ckpt {
            let prev = rt.turn.lock().unwrap().active_checkpoint.take();
            if let Some(prev) = prev {
                crate::gitops::delete_ref(&info.cwd, &prev.base_ref);
            }
            let shared_concurrent = self.mark_concurrent_checkpoints(id, &worktree_key);
            rt.turn.lock().unwrap().active_checkpoint = Some(ActiveCheckpoint {
                turn,
                user_seq,
                base_ref,
                base_tree,
                worktree_key,
                shared_concurrent,
            });
            true
        } else {
            false
        };

        let prompt = Prompt {
            text: adapter_text,
            images: prompt_images,
        };
        #[cfg(test)]
        {
            let hook = self.after_user_emit_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(id);
            }
        }
        if tx.send(AdapterCmd::Send(prompt.clone())).is_err() {
            // Tiny race: adapter exited right after running_tx; relaunch once before rolling back turn state.
            let info_now = rt.info.lock().unwrap().clone();
            let recovered = self
                .spec_for(&info_now, false, 120, 32)
                .and_then(|spec| self.launch_if_stopped(rt, spec))
                .is_ok_and(|tx2| tx2.send(AdapterCmd::Send(prompt)).is_ok());
            if !recovered {
                let aborted = {
                    let mut turn_rt = rt.turn.lock().unwrap();
                    if handoff.is_some() {
                        turn_rt.pending_handoff = handoff;
                    }
                    if installed_ckpt {
                        turn_rt.active_checkpoint.take()
                    } else {
                        None
                    }
                };
                if sent_title_hint {
                    rt.title_naming_hint_sent.store(false, Ordering::Release);
                }
                if sent_branch_hint {
                    rt.branch_naming_hint_sent.store(false, Ordering::Release);
                }
                if let Some(aborted) = aborted {
                    crate::gitops::delete_ref(&info.cwd, &aborted.base_ref);
                }
                if commit.started_new_turn || commit.user_taken_over_changed {
                    if commit.started_new_turn {
                        rt.turn.lock().unwrap().active_schedule_id = None;
                    }
                    self.persist_info_best_effort(rt, |i| {
                        let mut dirty = false;
                        if commit.started_new_turn {
                            i.turn = commit.prev_turn;
                            if i.status == SessionStatus::Running {
                                i.status = SessionStatus::Exited;
                            }
                            dirty = true;
                        }
                        if commit.user_taken_over_changed
                            && i.user_taken_over != commit.prev_user_taken_over
                        {
                            i.user_taken_over = commit.prev_user_taken_over;
                            dirty = true;
                        }
                        dirty
                    });
                }
                return Err(DeliverError::AfterCommit(
                    AppError::i18n("session.ended", "Session has ended").into(),
                ));
            }
        }
        if !is_schedule_origin
            && info.worktree.as_ref().is_some_and(|w| w.temporary_branch)
            && !is_control_slash
        {
            let rename_src = console_cmd
                .as_ref()
                .map(|(_, body)| body.as_str())
                .unwrap_or(text);
            let clean = strip_handoff_prefix(rename_src);
            if !clean.is_empty() {
                self.maybe_auto_rename_worktree(id, clean);
            }
        }
        Ok(())
    }

    fn save_images(&self, sid: &str, images: Vec<IncomingImage>) -> Result<(Vec<ImageRef>, Vec<PromptImage>)> {
        use base64::Engine;
        let mut refs = vec![];
        let mut out = vec![];
        if images.is_empty() {
            return Ok((refs, out));
        }
        let dir = uploads_dir(sid);
        std::fs::create_dir_all(&dir)?;
        for img in images {
            let ext = image_ext(&img.mime_type).ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.imageUnsupportedFormat",
                    format!("Unsupported image format {}; please use PNG / JPEG / GIF / WebP", img.mime_type),
                )
                .param("mime", img.mime_type.clone())
            })?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(img.data.as_bytes())
                .map_err(|_| AppError::coded(error_codes::INVALID_PARAMS, "session.imageInvalidData", "Invalid image data"))?;
            if bytes.len() > IMAGE_MAX {
                let mb = format!("{:.1}", bytes.len() as f64 / 1048576.0);
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.imageTooLarge",
                    format!("Image exceeds 5MB ({mb}MB); please compress it before sending"),
                )
                .param("mb", mb)
                .into());
            }
            let iid = uuid::Uuid::new_v4().simple().to_string();
            let path = dir.join(format!("{iid}.{ext}"));
            std::fs::write(&path, &bytes)?;
            refs.push(ImageRef {
                id: format!("{iid}.{ext}"),
                mime_type: img.mime_type.clone(),
            });
            out.push(PromptImage {
                mime_type: img.mime_type,
                path,
                data: img.data,
            });
        }
        Ok((refs, out))
    }

    /// Images of a queued message, read back from the upload directory
    fn load_images(&self, sid: &str, refs: &[ImageRef]) -> Result<Vec<PromptImage>> {
        use base64::Engine;
        refs.iter()
            .map(|r| {
                let path = uploads_dir(sid).join(&r.id);
                let bytes = std::fs::read(&path).map_err(|_| {
                    AppError::coded(error_codes::NOT_FOUND, "session.queuedImageMissing", "Image in queued message no longer exists")
                })?;
                Ok(PromptImage {
                    mime_type: r.mime_type.clone(),
                    data: base64::engine::general_purpose::STANDARD.encode(bytes),
                    path,
                })
            })
            .collect()
    }

    /// Delete the saved images of queued messages that won't be sent
    fn remove_images(&self, sid: &str, refs: &[ImageRef]) {
        for r in refs {
            let _ = std::fs::remove_file(uploads_dir(sid).join(&r.id));
        }
    }

    /// Read an image from a user message
    pub fn image(&self, sid: &str, image_id: &str) -> Result<Value> {
        use base64::Engine;
        self.get(sid)?;
        // Generated attachment and desktop checkpoint ids contain only letters, digits, dots and hyphens.
        let ok = !image_id.is_empty()
            && image_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
            && !image_id.starts_with('.');
        if !ok {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.imageInvalidId", "Invalid image ID").into());
        }
        let ext = image_id.rsplit('.').next().unwrap_or("");
        let mime = match ext {
            "png" => "image/png",
            "jpg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.imageInvalidId", "Invalid image ID").into()),
        };
        let bytes = std::fs::read(uploads_dir(sid).join(image_id))
            .map_err(|_| AppError::coded(error_codes::NOT_FOUND, "session.imageNotFound", "Image not found"))?;
        Ok(json!({
            "mimeType": mime,
            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        }))
    }

    /// Save the queue and sync it onto the session info so clients can show it. An empty queue is no longer held
    pub(super) fn sync_queue(&self, rt: &SessionRt) {
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return;
        }
        let (list, items) = {
            let q = rt.queue.lock().unwrap();
            (q.iter().map(Queued::view).collect::<Vec<_>>(), serde_json::to_string(&*q).unwrap_or_else(|_| "[]".into()))
        };
        let sid = rt.info.lock().unwrap().id.clone();
        if let Err(e) = self.store.save_queue(&sid, &items) {
            crate::warn!("failed to save queued messages for session {sid}: {e}");
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            let paused = if list.is_empty() { None } else { i.queue_paused.clone() };
            if i.queued == list && i.queue_paused == paused {
                return;
            }
            i.queued = list;
            i.queue_paused = paused;
            i.clone()
        };
        self.broadcast_updated(&info);
    }

    /// Hold the queue (`why`: restart / interrupt / user / handoff) or let it go again (None). Only a non-empty queue is held
    pub(super) fn set_queue_paused(&self, rt: &SessionRt, why: Option<&str>) {
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return;
        }
        let empty = rt.queue.lock().unwrap().is_empty();
        let info = {
            let mut i = rt.info.lock().unwrap();
            let v = why.filter(|_| !empty).map(String::from);
            if i.queue_paused == v {
                return;
            }
            i.queue_paused = v;
            i.clone()
        };
        // Kept with the session, so a restart doesn't lose why it was held
        let _ = self.store.save_session(&info);
        self.broadcast_updated(&info);
    }

    /// `session.queue`. On one message (`id`): remove recalls it (returns the text; the client puts it back in the input
    /// box), sendNow interrupts the current turn and sends it, edit {text}, move {to}. On the whole queue: pause, resume
    /// (an idle session sends the next message at once), clear
    pub fn queue_action(self: &Arc<Self>, id: &str, p: &Value) -> Result<Value> {
        let rt = self.get(id)?;
        let action = p["action"].as_str().unwrap_or("");
        match action {
            "pause" => {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if let Some(err) = rt.busy_transition_error() {
                    return Err(err.into());
                }
                self.set_queue_paused(&rt, Some("user"));
                return Ok(Value::Null);
            }
            "resume" => {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if let Some(err) = rt.busy_transition_error() {
                    return Err(err.into());
                }
                self.set_queue_paused(&rt, None);
                // The turn the restart cut off goes first; the queue follows once it ends
                if rt.info.lock().unwrap().restart_interrupted {
                    drop(_delivery);
                    self.interrupted_action(id, "continue")?;
                    return Ok(Value::Null);
                }
                let (status, has_bg_tasks) = {
                    let i = rt.info.lock().unwrap();
                    (i.status, !i.background_tasks.is_empty())
                };
                let busy = matches!(status, SessionStatus::Running | SessionStatus::WaitingPermission | SessionStatus::Starting);
                let restart_pending = rt.proc.lock().unwrap().restart_pending;
                let pending_worktree = rt.turn.lock().unwrap().pending_enter_worktree.is_some();
                let watch_active = rt.watch_active.load(Ordering::Relaxed);
                if !busy && !restart_pending && !pending_worktree && !has_bg_tasks && !watch_active {
                    let next = rt.queue.lock().unwrap().pop_front();
                    if let Some(item) = next {
                        self.sync_queue(&rt);
                        self.send_queued_locked(&rt, item, None)?;
                    }
                }
                return Ok(Value::Null);
            }
            "clear" => {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if let Some(err) = rt.busy_transition_error() {
                    return Err(err.into());
                }
                let items: Vec<Queued> = rt.queue.lock().unwrap().drain(..).collect();
                self.sync_queue(&rt);
                for it in items {
                    self.remove_images(id, &it.images);
                }
                return Ok(Value::Null);
            }
            "mergeAll" => {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if let Some(err) = rt.busy_transition_error() {
                    return Err(err.into());
                }
                let merged_count = {
                    let mut q = rt.queue.lock().unwrap();
                    let user_count = q
                        .iter()
                        .filter(|x| x.origin.as_deref() != Some(crate::scheduler::SCHEDULE_ORIGIN))
                        .count();
                    if user_count < 2 {
                        return Ok(json!({ "merged": user_count }));
                    }
                    let items: Vec<Queued> = q.drain(..).collect();
                    let mut texts = Vec::with_capacity(user_count);
                    let mut images = Vec::new();
                    let mut reads = Vec::new();
                    let mut seen_reads = std::collections::HashSet::new();
                    let mut origin = None;
                    let mut human_takeover = false;
                    let mut kept_schedules = Vec::new();
                    let mut first_user_pos: Option<usize> = None;
                    for it in items {
                        if it.origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                            kept_schedules.push(it);
                            continue;
                        }
                        if first_user_pos.is_none() {
                            first_user_pos = Some(kept_schedules.len());
                        }
                        if !it.text.trim().is_empty() {
                            texts.push(it.text);
                        }
                        images.extend(it.images);
                        for r in it.reads {
                            if seen_reads.insert(r.clone()) {
                                reads.push(r);
                            }
                        }
                        if origin.is_none() {
                            origin = it.origin;
                        }
                        human_takeover |= it.human_takeover;
                    }
                    let merged = Queued {
                        id: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
                        text: texts.join("\n\n"),
                        images,
                        now: false,
                        origin,
                        reads,
                        human_takeover,
                        schedule_id: None,
                    };
                    let insert_at = first_user_pos.unwrap_or(kept_schedules.len());
                    kept_schedules.insert(insert_at, merged);
                    q.extend(kept_schedules);
                    user_count
                };
                self.sync_queue(&rt);
                return Ok(json!({ "merged": merged_count }));
            }
            "steer" => {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if let Some(err) = rt.busy_transition_error() {
                    return Err(err.into());
                }
                let qid_opt = p["id"].as_str().filter(|s| !s.is_empty());
                let gone = || AppError::coded(error_codes::NOT_FOUND, "session.queueAlreadySent", "This message has already been sent");
                let item = {
                    let mut q = rt.queue.lock().unwrap();
                    if let Some(qid) = qid_opt {
                        let pos = q.iter().position(|x| x.id == qid).ok_or_else(gone)?;
                        if q[pos].origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                            return Err(AppError::unsupported(
                                "session.cannotSteerScheduled",
                                "Scheduled messages cannot be steered mid-turn",
                            )
                            .into());
                        }
                        q.remove(pos).unwrap()
                    } else {
                        let pos = q
                            .iter()
                            .position(|x| x.origin.as_deref() != Some(crate::scheduler::SCHEDULE_ORIGIN))
                            .ok_or_else(gone)?;
                        q.remove(pos).unwrap()
                    }
                };
                let text = item.text.clone();
                let info = rt.info.lock().unwrap().clone();
                let busy = matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    || (info.status == SessionStatus::Starting
                        && info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()));
                let restart_pending = rt.proc.lock().unwrap().restart_pending;
                let pending_worktree = rt.turn.lock().unwrap().pending_enter_worktree.is_some();
                let can_steer = supports_mid_turn_steer(
                    self,
                    &info,
                    steer_probe_text(&info, &item.text),
                    !item.images.is_empty(),
                )
                    && !restart_pending
                    && !pending_worktree;
                if busy && self.running_tx(&rt).is_some() && !can_steer {
                    // Tool cannot steer this prompt mid-turn (e.g. ACP slash command or Kiro image):
                    // keep it safely at the front of the queue instead of interrupting/killing the running turn.
                    rt.queue.lock().unwrap().push_front(item);
                    self.sync_queue(&rt);
                    return Err(AppError::unsupported(
                        "session.steerUnavailable",
                        "Mid-turn steering is not available for this message right now; it remains queued",
                    )
                    .into());
                }
                self.sync_queue(&rt);
                self.send_queued_locked(&rt, item, None)?;
                return Ok(json!({ "text": text, "steered": true }));
            }
            _ => {}
        }
        let qid = p["id"].as_str().ok_or_else(|| {
            AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: id").param("param", "id")
        })?;
        let gone = || AppError::coded(error_codes::NOT_FOUND, "session.queueAlreadySent", "This message has already been sent");
        let _delivery = rt.delivery_lock.lock().unwrap();
        if let Some(err) = rt.busy_transition_error() {
            return Err(err.into());
        }
        match action {
            "edit" => {
                let text = p["text"].as_str().unwrap_or("");
                let info = rt.info.lock().unwrap().clone();
                {
                    let q = rt.queue.lock().unwrap();
                    let item = q.iter().find(|x| x.id == qid).ok_or_else(gone)?;
                    if item.origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                        return Err(AppError::unsupported(
                            "session.cannotEditScheduled",
                            "Scheduled messages in the queue cannot be edited directly",
                        )
                        .into());
                    }
                    if text.trim().is_empty() && item.images.is_empty() {
                        return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.messageEmpty", "Message cannot be empty").into());
                    }
                }
                // Re-validate internal Yi Console slash commands so queue editing cannot bypass pre-queue auth.
                self.check_console_slash_command(&info, text)?;
                {
                    let mut q = rt.queue.lock().unwrap();
                    let item = q.iter_mut().find(|x| x.id == qid).ok_or_else(gone)?;
                    item.text = text.to_string();
                }
                self.sync_queue(&rt);
                return Ok(Value::Null);
            }
            "move" => {
                let to = p["to"].as_u64().ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: to").param("param", "to")
                })? as usize;
                {
                    let mut q = rt.queue.lock().unwrap();
                    let pos = q.iter().position(|x| x.id == qid).ok_or_else(gone)?;
                    let item = q.remove(pos).unwrap();
                    let to = to.min(q.len());
                    q.insert(to, item);
                }
                self.sync_queue(&rt);
                return Ok(Value::Null);
            }
            "remove" | "sendNow" => {}
            _ => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.unknownAction",
                    format!("Unknown action: {action}"),
                )
                .param("action", action)
                .into());
            }
        }
        let item = {
            let mut q = rt.queue.lock().unwrap();
            let pos = q.iter().position(|x| x.id == qid).ok_or_else(gone)?;
            q.remove(pos).unwrap()
        };
        let text = item.text.clone();
        if action == "remove" {
            self.sync_queue(&rt);
            // Release delivery_lock before reading/base64-encoding attached images from disk so other operations aren't stalled.
            drop(_delivery);
            let images: Vec<Value> = item
                .images
                .iter()
                .filter_map(|r| self.image(id, &r.id).ok())
                .collect();
            let payload = json!({ "text": text, "images": images });
            self.remove_images(id, &item.images);
            return Ok(payload);
        }
        let busy = {
            let i = rt.info.lock().unwrap();
            matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || (i.status == SessionStatus::Starting
                    && i.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
        };
        match self.running_tx(&rt) {
            Some(tx) if busy => {
                rt.queue.lock().unwrap().push_front(Queued { now: true, ..item });
                rt.turn.lock().unwrap().interrupted = true;
                let _ = tx.send(AdapterCmd::Interrupt);
                self.sync_queue(&rt);
                Ok(json!({ "text": text }))
            }
            _ => {
                self.sync_queue(&rt);
                self.send_queued_locked(&rt, item, None)?;
                Ok(json!({ "text": text }))
            }
        }
    }

    /// Turn ended: restart the process first if needed (permission mode change), execute queued account failover,
    /// or send the next queued message.
    pub(super) fn after_turn(self: &Arc<Self>, sid: &str, gen: u64, stop_reason: Option<&str>) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        let (was_interrupted, limited) = {
            let mut turn_rt = rt.turn.lock().unwrap();
            (
                std::mem::take(&mut turn_rt.interrupted)
                    || matches!(stop_reason, Some("interrupted" | "cancelled")),
                std::mem::take(&mut turn_rt.limited),
            )
        };
        if !limited && !was_interrupted {
            self.set_info(sid, gen, |i| {
                let h = std::mem::take(&mut i.limit_hits) > 0;
                let p = i.auto_resume_paused.take().is_some();
                h || p
            });
            rt.turn.lock().unwrap().failover_tried.clear();
            let (agent_id, aid) = {
                let i = rt.info.lock().unwrap();
                (i.agent_id(), i.account_id.clone())
            };
            if let (Some(agent_id), Some(aid)) = (agent_id, aid) {
                if self.accounts.clear_limited_state(&agent_id, &aid) {
                    self.publish_accounts_updated(&agent_id, None);
                }
            }
        }
        if !was_interrupted {
            let pending_failover = {
                let _delivery = rt.delivery_lock.lock().unwrap();
                let idle = rt.info.lock().unwrap().status == SessionStatus::Idle;
                if idle && self.alive(sid, gen).is_some() && rt.busy_transition_error().is_none() {
                    rt.turn.lock().unwrap().pending_failover.take()
                } else {
                    // Do not let a stale rate-limit failover ambush a concurrently started turn.
                    if !idle {
                        rt.turn.lock().unwrap().pending_failover = None;
                    }
                    None
                }
            };
            if let Some((target_id, resets_at, limit)) = pending_failover {
                match self.switch_session_account(sid, &target_id, Some("rate_limit_failover"), true) {
                    Ok(switched) => {
                        let deferred = rt.proc.lock().unwrap().restart_pending
                            || matches!(
                                switched.status,
                                SessionStatus::Running | SessionStatus::WaitingPermission
                            );
                        if !deferred {
                            let text = self.failover_continue_text(&switched);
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
                                self.emit(sid, 0, EventBody::error_coded(detail, format!("Auto-continue after switching to backup account failed: {e}")));
                            }
                        }
                        return;
                    }
                    Err(e) => {
                        let detail = ErrorDetail::new("account.autoFailoverFailed")
                            .param_cause("cause", error_detail_of(&e), e.to_string());
                        self.emit(sid, 0, EventBody::error_coded(detail, format!("Automatic switch to backup account failed: {e}")));
                        self.fallback_plan_resume(sid, resets_at, limit);
                    }
                }
            }
        } else {
            let mut turn_rt = rt.turn.lock().unwrap();
            turn_rt.pending_failover = None;
            turn_rt.pending_enter_worktree = None;
        }
        // A deferred worktree migration or restart would also end background tasks or an active wakeup watch; wait until they finish.
        // Verify `status == Idle` under `delivery_lock` before executing deferred transitions.
        let (tasks_left, deferred_worktree, take_restart) = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            let (idle, has_bg) = {
                let i = rt.info.lock().unwrap();
                (i.status == SessionStatus::Idle, !i.background_tasks.is_empty())
            };
            if !idle || self.alive(sid, gen).is_none() || rt.busy_transition_error().is_some() {
                return;
            }
            let tasks_left = has_bg || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed);
            if !tasks_left {
                if let Some(req) = rt.turn.lock().unwrap().pending_enter_worktree.take() {
                    (false, Some(req), false)
                } else {
                    let take_restart = std::mem::take(&mut rt.proc.lock().unwrap().restart_pending);
                    (false, None, take_restart)
                }
            } else {
                (true, None, false)
            }
        };
        if let Some(req) = deferred_worktree {
            // Run git worktree creation & process retirement off the adapter task so it neither blocks
            // tokio workers nor self-deadlocks waiting on this adapter's own rx to drop, then drain
            // rt.queue without checking the pre-retirement process generation.
            self.run_deferred_enter_worktree(sid, &rt, req, limited);
            return;
        }
        if !tasks_left {
            if take_restart {
                let hub = self.clone();
                let sid_owned = sid.to_string();
                let rt_owned = rt.clone();
                let stop_reason_owned = stop_reason.map(str::to_string);
                let work = move || {
                    let (restart_err, dispatch_err) = {
                        let mut restart_err: Option<anyhow::Error> = None;
                        let mut dispatch_err: Option<anyhow::Error> = None;
                        let _delivery = rt_owned.delivery_lock.lock().unwrap();
                        if hub.alive(&sid_owned, gen).is_none() {
                            return;
                        }
                        let still_settled = !rt_owned.deleted.load(std::sync::atomic::Ordering::Acquire)
                            && rt_owned.busy_transition_error().is_none()
                            && {
                                let i = rt_owned.info.lock().unwrap();
                                i.status == SessionStatus::Idle && i.background_tasks.is_empty()
                            }
                            && !rt_owned.watch_active.load(std::sync::atomic::Ordering::Relaxed);
                        if !still_settled {
                            if !rt_owned.deleted.load(std::sync::atomic::Ordering::Acquire) {
                                rt_owned.proc.lock().unwrap().restart_pending = true;
                            }
                            return;
                        }
                        if let Err(e) = hub.relaunch(&rt_owned) {
                            // Restore restart_pending and hold queued messages instead of dispatching them to the stale pre-restart process.
                            rt_owned.proc.lock().unwrap().restart_pending = true;
                            restart_err = Some(e);
                        }
                        // `relaunch` sets status to `Starting` (and `emit_user_message` transitions `Starting` -> `Running`
                        // when starting a turn); keep holding `delivery_lock` so no concurrent turn starts before the queued item is dispatched.
                        if restart_err.is_none()
                            && !rt_owned.deleted.load(std::sync::atomic::Ordering::Acquire)
                            && rt_owned.busy_transition_error().is_none()
                        {
                            dispatch_err = hub.dispatch_next_queued_locked(&rt_owned, limited, was_interrupted);
                        }
                        (restart_err, dispatch_err)
                    };
                    if let Some(e) = restart_err {
                        let detail = ErrorDetail::new("session.restartFailed")
                            .param_cause("cause", error_detail_of(&e), e.to_string());
                        hub.emit(&sid_owned, 0, EventBody::error_coded(detail, format!("Failed to restart session: {e}")));
                    } else if let Some(e) = dispatch_err {
                        let detail = ErrorDetail::new("session.sendQueuedFailed")
                            .param_cause("cause", error_detail_of(&e), e.to_string());
                        hub.emit(&sid_owned, 0, EventBody::error_coded(detail, format!("Failed to send queued message: {e}")));
                    }
                    let (is_idle, has_bg) = {
                        let i = rt_owned.info.lock().unwrap();
                        (i.status == SessionStatus::Idle, !i.background_tasks.is_empty())
                    };
                    if is_idle {
                        hub.collab.on_turn_settled(
                            &hub,
                            &sid_owned,
                            stop_reason_owned.as_deref(),
                            !rt_owned.queue.lock().unwrap().is_empty(),
                            has_bg || rt_owned.watch_active.load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                };
                // Run deferred relaunch off the adapter task on a Tokio runtime (matching
                // `run_deferred_enter_worktree` and `restart_when_settled`) so the adapter immediately
                // returns to process `AdapterCmd::Kill` and drop `rx` instead of self-stalling on exit wait.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(work);
                } else {
                    work();
                }
                return;
            }
            let dispatch_err = {
                let _delivery = rt.delivery_lock.lock().unwrap();
                let (idle, has_bg) = {
                    let i = rt.info.lock().unwrap();
                    (i.status == SessionStatus::Idle, !i.background_tasks.is_empty())
                };
                if !idle
                    || has_bg
                    || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
                    || self.alive(sid, gen).is_none()
                    || rt.busy_transition_error().is_some()
                    || rt.proc.lock().unwrap().restart_pending
                    || rt.turn.lock().unwrap().pending_enter_worktree.is_some()
                {
                    return;
                }
                self.dispatch_next_queued_locked(&rt, limited, was_interrupted)
            };
            if let Some(e) = dispatch_err {
                let detail = ErrorDetail::new("session.sendQueuedFailed")
                    .param_cause("cause", error_detail_of(&e), e.to_string());
                self.emit(sid, 0, EventBody::error_coded(detail, format!("Failed to send queued message: {e}")));
            }
            let (is_idle, has_bg) = {
                let i = rt.info.lock().unwrap();
                (i.status == SessionStatus::Idle, !i.background_tasks.is_empty())
            };
            if is_idle {
                self.collab.on_turn_settled(
                    self,
                    sid,
                    stop_reason,
                    !rt.queue.lock().unwrap().is_empty(),
                    has_bg || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed),
                );
            }
            return;
        } else if rt.turn.lock().unwrap().pending_enter_worktree.is_some()
            || rt.proc.lock().unwrap().restart_pending
        {
            // Keep queued messages held until background tasks settle and `restart_when_settled` migrates/relaunches
            // the session, rather than dispatching them into the old process or main repo.
            return;
        }
        let err = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            let idle = rt.info.lock().unwrap().status == SessionStatus::Idle;
            if !idle
                || self.alive(sid, gen).is_none()
                || rt.busy_transition_error().is_some()
                || rt.proc.lock().unwrap().restart_pending
                || rt.turn.lock().unwrap().pending_enter_worktree.is_some()
            {
                return;
            }
            self.dispatch_next_queued_locked(&rt, limited, was_interrupted)
        };
        if let Some(e) = err {
            let detail = ErrorDetail::new("session.sendQueuedFailed")
                .param_cause("cause", error_detail_of(&e), e.to_string());
            self.emit(sid, 0, EventBody::error_coded(detail, format!("Failed to send queued message: {e}")));
        }
        let (is_idle, has_bg) = {
            let i = rt.info.lock().unwrap();
            (i.status == SessionStatus::Idle, !i.background_tasks.is_empty())
        };
        if is_idle {
            self.collab.on_turn_settled(
                self,
                sid,
                stop_reason,
                !rt.queue.lock().unwrap().is_empty(),
                has_bg || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed),
            );
        }
    }

    /// Pop and deliver the next eligible queued message while holding `rt.delivery_lock`.
    pub(super) fn dispatch_next_queued_locked(
        self: &Arc<Self>,
        rt: &Arc<SessionRt>,
        limited: bool,
        was_interrupted: bool,
    ) -> Option<anyhow::Error> {
        let (paused, rate_limited) = {
            let info = rt.info.lock().unwrap();
            (
                info.queue_paused.is_some(),
                info.auto_resume.is_some() || info.auto_resume_paused.is_some(),
            )
        };
        let (next, hold) = {
            let mut q = rt.queue.lock().unwrap();
            match q.front() {
                // Queued messages would only hit the limit again; they go after the automatic continue (or the user's next message)
                _ if limited => (None, false),
                // "Send now" goes even while the queue is held
                Some(f) if f.now => (q.pop_front(), false),
                // Keep queued scheduled triggers held while usage-limit auto-resume is active/paused
                Some(f)
                    if rate_limited
                        && f.origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) =>
                {
                    (None, false)
                }
                Some(_) if paused => (None, false),
                // The user interrupted: hold the rest until they resume it
                Some(_) if was_interrupted => (None, true),
                Some(_) => (q.pop_front(), false),
                None => (None, false),
            }
        };
        if hold {
            self.set_queue_paused(rt, Some("interrupt"));
        }
        self.sync_queue(rt);
        next.and_then(|item| self.send_queued_locked(rt, item, Some("error")).err())
    }

    /// Execute a deferred `enter_worktree` migration on a blocking thread and then drain `rt.queue`
    /// into the newly migrated worktree without depending on the retired process generation.
    pub(super) fn run_deferred_enter_worktree(
        self: &Arc<Self>,
        sid: &str,
        rt: &Arc<SessionRt>,
        req: PendingEnterWorktree,
        limited: bool,
    ) {
        let hub = self.clone();
        let sid = sid.to_string();
        let rt = rt.clone();
        let work = move || {
            let enter_err = hub
                .enter_worktree(
                    &sid,
                    req.name.as_deref(),
                    req.branch.as_deref(),
                    req.base.as_deref(),
                )
                .err();
            if let Some(e) = enter_err.as_ref() {
                let detail = ErrorDetail::new("worktree.deferredEnterFailed")
                    .param_cause("cause", error_detail_of(e), e.to_string());
                hub.emit(
                    &sid,
                    0,
                    EventBody::error_coded(detail, format!("Failed to move into worktree after turn ended: {e}")),
                );
            }
            let (restart_err, err) = {
                let _delivery = rt.delivery_lock.lock().unwrap();
                if rt.deleted.load(Ordering::Acquire) || rt.busy_transition_error().is_some() {
                    return;
                }
                let busy = {
                    let i = rt.info.lock().unwrap();
                    matches!(
                        i.status,
                        SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingPermission
                    ) || !i.background_tasks.is_empty()
                        || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
                };
                if busy || rt.turn.lock().unwrap().pending_enter_worktree.is_some() {
                    return;
                }
                let mut restart_err = None;
                if enter_err.is_some() && std::mem::take(&mut rt.proc.lock().unwrap().restart_pending) {
                    if let Err(re) = hub.relaunch(&rt) {
                        rt.proc.lock().unwrap().restart_pending = true;
                        restart_err = Some(re);
                    }
                }
                let dispatch_err = if restart_err.is_none() && !rt.proc.lock().unwrap().restart_pending {
                    hub.dispatch_next_queued_locked(&rt, limited, false)
                } else {
                    None
                };
                (restart_err, dispatch_err)
            };
            if let Some(re) = restart_err {
                let rdetail = ErrorDetail::new("session.restartFailed")
                    .param_cause("cause", error_detail_of(&re), re.to_string());
                hub.emit(&sid, 0, EventBody::error_coded(rdetail, format!("Failed to restart session: {re}")));
            } else if let Some(e) = err {
                let detail = ErrorDetail::new("session.sendQueuedFailed")
                    .param_cause("cause", error_detail_of(&e), e.to_string());
                hub.emit(&sid, 0, EventBody::error_coded(detail, format!("Failed to send queued message: {e}")));
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(work);
        } else {
            work();
        }
    }

    pub(super) fn resume_fallback(&self, sid: &str, gen: u64) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        let info_snap = {
            let mut snap = None;
            self.persist_info_best_effort(&rt, |i| {
                snap = Some(i.clone());
                let a = i.external_id.take().is_some();
                let b = i.synced_users.take().is_some();
                a || b
            });
            snap
        };
        let settings_snap = self.settings.read().unwrap().clone();
        if info_snap
            .as_ref()
            .and_then(|i| self.agents.resolve_session(i, &settings_snap))
            .is_some_and(|a| a.needs_resume_fallback_digest())
        {
            if rt.turn.lock().unwrap().pending_handoff.is_none() {
                if let Some(digest) = self.handoff_digest(sid) {
                    let mut turn_rt = rt.turn.lock().unwrap();
                    if turn_rt.pending_handoff.is_none() {
                        turn_rt.pending_handoff = Some(digest);
                    }
                }
            }
        }
    }

    pub(super) fn fork_fallback(&self, sid: &str, gen: u64, handoff: Option<String>) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        // Release MCP proxy bindings so an in-place restarted child (Claude fallback) can rebind cleanly.
        self.desktop.release_proxy(sid);
        self.browsers.release_proxy(sid);
        self.memories.release_proxy(sid);
        self.session_mcp.release_proxy(sid);
        self.review_mcp.release_proxy(sid);
        self.console_mcp.release_proxy(sid);
        self.bot_mcp.release_proxy(sid);
        self.clients.release_proxies(sid);
        if let Some(h) = handoff {
            let mut turn_rt = rt.turn.lock().unwrap();
            turn_rt.pending_handoff = Some(h);
            turn_rt.side_context_pending = false;
        }
    }

    /// Snapshot of currently streaming (unfinalized) assistant text for a running session
    pub(crate) fn live_text_snapshot(&self, sid: &str) -> String {
        let Ok(rt) = self.get(sid) else {
            return String::new();
        };
        let turn_rt = rt.turn.lock().unwrap();
        if turn_rt.live_text.is_empty() {
            return String::new();
        }
        let parts: Vec<&str> = turn_rt
            .live_text
            .segments
            .iter()
            .map(|s| s.text.trim())
            .filter(|s| !s.is_empty())
            .collect();
        parts.join("\n\n")
    }

    /// True when a side chat can safely use a provider-native fork (`claude --fork-session` / Codex `thread/fork` / `pi --fork`)
    /// from its parent session: same provider & account, strong native session id, and parent is currently idle.
    pub(crate) fn can_native_fork_side(&self, info: &SessionInfo) -> Option<(String, String)> {
        if !info.side_chat
            || info.review.is_some()
            || info.collab.is_some()
            || info.mode != SessionMode::Structured
            || info.external_id.is_some()
        {
            return None;
        }
        let settings_snap = self.settings.read().unwrap().clone();
        if !self
            .agents
            .resolve_session(info, &settings_snap)
            .is_some_and(|a| a.capabilities(&settings_snap).native_fork)
        {
            return None;
        }
        let pid = info.parent_id.as_deref()?;
        let parent_rt = self.get(pid).ok()?;
        if parent_rt.watch_active.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let parent = parent_rt.info.lock().unwrap().clone();
        if parent.mode != SessionMode::Structured
            || parent.tool != info.tool
            || parent.account_id != info.account_id
            || !parent.background_tasks.is_empty()
            || matches!(parent.status, SessionStatus::Running | SessionStatus::WaitingPermission)
        {
            return None;
        }
        let parent_ext = parent.external_id.filter(|s| !s.trim().is_empty())?;
        Some((pid.to_string(), parent_ext))
    }

    /// Concise framing guardrail sent on the first turn of a natively forked side chat (history is already in the fork)
    pub(super) fn side_chat_native_framing(&self, parent_id: &str) -> String {
        let parent_meta = self.info(parent_id).ok();
        let mut out = String::from(
            "<yi-side-context>\nYou are in a side chat beside the main conversation sharing the same workspace.\nThe main conversation may still be running in parallel. Answer the user's questions concisely; do NOT continue, finish, or redo the main conversation's task, and do NOT edit, write, or commit workspace files unless the user explicitly asks you to and permission allows it.\nYour conversation starts from a fork of the main conversation.",
        );
        if let Some(ref info) = parent_meta {
            if !info.title.trim().is_empty() {
                out.push_str(&format!(
                    "\nMain session: \"{}\" (id={}, status={:?}).",
                    truncate(info.title.trim(), 120),
                    parent_id,
                    info.status
                ));
            } else {
                out.push_str(&format!(
                    "\nMain session id={} (status={:?}).",
                    parent_id, info.status
                ));
            }
            if let Some(act) = info
                .turn
                .as_ref()
                .filter(|t| t.ended_at.is_none())
                .and_then(|t| t.activity.as_ref())
            {
                out.push_str(&format!(
                    "\nMain session live activity: {} — {}",
                    act.name,
                    truncate(&act.title, 180)
                ));
            }
        }
        out.push_str(&format!(
            "\nUse yi_call({{\"action\":\"session.read\",\"args\":{{\"sessionId\":\"{parent_id}\"}}}}) from yi_console if you need the main conversation's latest live state.\n</yi-side-context>"
        ));
        out
    }

    /// Portable side-chat context: framing guardrail + budgeted intact-message selection (T3 Code priority:
    /// live streaming output -> latest user -> latest assistant -> original first user -> newest-to-oldest fill)
    /// + omitted seq pointers for on-demand recovery via `yi_session` `session_call(action="read")`.
    pub(super) fn side_context_digest(&self, parent_id: &str) -> String {
        const TOTAL_BUDGET: usize = 16_000;
        const ITEM_MAX_CHARS: usize = 6_000;
        const LIVE_MAX_CHARS: usize = 4_000;
        const MAX_OMITTED_SEQS: usize = 20;

        #[derive(Clone)]
        struct Entry {
            seq: i64,
            is_user: bool,
            is_assistant: bool,
            rendered: String,
            chars: usize,
        }

        let parent_meta = self.info(parent_id).ok();
        if let Some(ref info) = parent_meta {
            if info.tool == ToolKind::Browser {
                let b = info.browser.as_ref();
                let cname = b.map(|m| m.profile_name.as_str()).filter(|s| !s.is_empty()).unwrap_or("Default");
                let tabs_desc = b
                    .map(|m| {
                        m.tabs
                            .iter()
                            .map(|t| {
                                let mark = if m.active_tab.as_deref() == Some(t.id.as_str()) { "*" } else { "" };
                                format!("{mark}{} ({})", if t.title.is_empty() { &t.url } else { &t.title }, t.url)
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "about:blank".into());
                return format!(
                    "<yi-side-context>\nYou are the AI Copilot side chat inside an isolated Web Browser session.\nBrowser session: \"{}\" (id={}, container=\"{}\", profileId={}).\nKnown tabs: {}.\nThe yi_browser MCP tools directly share and control this live browser session (with its logged-in cookies, storage, and open tabs). Start by calling browser_tabs / browser_snapshot to inspect the live page.\n</yi-side-context>",
                    truncate(info.title.trim(), 120),
                    parent_id,
                    truncate(cname, 80),
                    b.map(|m| m.profile_id.as_str()).unwrap_or(""),
                    truncate(&tabs_desc, 1200)
                );
            }
        }
        let (evs, has_older) = self.store.events_tail(parent_id, None, 300).unwrap_or_default();
        let mut entries: Vec<Entry> = Vec::new();
        for ev in evs {
            let (is_user, is_assistant, label, body) = match ev.body {
                EventBody::UserMessage { text, .. } => {
                    let clean = strip_handoff_prefix(&text).trim();
                    if clean.is_empty() {
                        continue;
                    }
                    (true, false, "User", truncate_for_side(clean, ITEM_MAX_CHARS, parent_id, ev.seq))
                }
                EventBody::AssistantText { text, .. } => {
                    let clean = text.trim();
                    if clean.is_empty() {
                        continue;
                    }
                    (false, true, "Assistant", truncate_for_side(clean, ITEM_MAX_CHARS, parent_id, ev.seq))
                }
                EventBody::Plan { entries: plan, .. } => {
                    if plan.is_empty() {
                        continue;
                    }
                    let text = plan
                        .iter()
                        .map(|p| format!("[{}] {}", p.status, p.content))
                        .collect::<Vec<_>>()
                        .join("; ");
                    (false, false, "Plan", truncate(&text, 600))
                }
                EventBody::ToolCall { name, title, .. } => {
                    (false, false, "Tool", format!("{name}: {}", truncate(title.trim(), 240)))
                }
                EventBody::Error { message, .. } => {
                    let clean = message.trim();
                    if clean.is_empty() {
                        continue;
                    }
                    (false, false, "Error", truncate(clean, 240))
                }
                _ => continue,
            };
            let rendered = format!("[seq={} {label}]\n{body}", ev.seq);
            let chars = rendered.chars().count();
            entries.push(Entry {
                seq: ev.seq,
                is_user,
                is_assistant,
                rendered,
                chars,
            });
        }

        let live_raw = self.live_text_snapshot(parent_id);
        let live_section = if live_raw.is_empty() {
            None
        } else {
            let trimmed = truncate(&live_raw, LIVE_MAX_CHARS);
            Some(format!("[in-progress assistant output (streaming)]\n{trimmed}"))
        };

        let mut out = String::from(
            "<yi-side-context>\nYou are in a side chat beside the main conversation sharing the same workspace.\nThe main conversation may still be running in parallel. Answer the user's questions concisely; do NOT continue, finish, or redo the main conversation's task, and do NOT edit, write, or commit workspace files unless the user explicitly asks you to and permission allows it.",
        );
        if let Some(ref info) = parent_meta {
            if !info.title.trim().is_empty() {
                out.push_str(&format!(
                    "\nMain session: \"{}\" (id={}, tool={}, status={:?}).",
                    truncate(info.title.trim(), 120),
                    parent_id,
                    info.tool.as_str(),
                    info.status
                ));
            } else {
                out.push_str(&format!(
                    "\nMain session id={} (tool={}, status={:?}).",
                    parent_id,
                    info.tool.as_str(),
                    info.status
                ));
            }
            if let Some(act) = info
                .turn
                .as_ref()
                .filter(|t| t.ended_at.is_none())
                .and_then(|t| t.activity.as_ref())
            {
                out.push_str(&format!(
                    "\nMain session live activity: {} — {}",
                    act.name,
                    truncate(&act.title, 180)
                ));
            }
        }

        let footer = format!(
            "\nUse yi_call({{\"action\":\"session.read\",\"args\":{{\"sessionId\":\"{parent_id}\"}}}}) from yi_console to see the main conversation's live progress or recover omitted/truncated items by seq.\n</yi-side-context>"
        );
        let fixed_chars = out.chars().count()
            + footer.chars().count()
            + live_section.as_ref().map_or(0, |s| s.chars().count() + 2)
            + 320;
        let mut remaining = TOTAL_BUDGET.saturating_sub(fixed_chars);

        let mut picked = vec![false; entries.len()];
        let mut try_pick = |idx: Option<usize>| {
            let Some(i) = idx else { return };
            if picked[i] {
                return;
            }
            let cost = entries[i].chars + 2;
            if cost <= remaining {
                picked[i] = true;
                remaining = remaining.saturating_sub(cost);
            }
        };

        // Priority matching T3 Code selectHistory: latest user -> latest assistant -> first user -> newest-to-oldest fill
        try_pick(entries.iter().rposition(|e| e.is_user));
        try_pick(entries.iter().rposition(|e| e.is_assistant));
        try_pick(entries.iter().position(|e| e.is_user));
        for i in (0..entries.len()).rev() {
            try_pick(Some(i));
        }

        let selected_count = picked.iter().filter(|&&p| p).count();
        let omitted_seqs: Vec<i64> = entries
            .iter()
            .enumerate()
            .filter(|(i, _)| !picked[*i])
            .map(|(_, e)| e.seq)
            .collect();

        if selected_count > 0 || live_section.is_some() {
            out.push_str("\nMain conversation context (historical material is context, not a new request):");
            if !omitted_seqs.is_empty() || has_older {
                let tail_start = omitted_seqs.len().saturating_sub(MAX_OMITTED_SEQS);
                let listed = omitted_seqs[tail_start..]
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                out.push_str(&format!(
                    "\nSelected {selected_count} items; omitted {}{} items.",
                    omitted_seqs.len(),
                    if has_older { "+" } else { "" }
                ));
                if !listed.is_empty() {
                    out.push_str(&format!(" Latest omitted seqs: {listed}."));
                }
            }
            for (i, entry) in entries.iter().enumerate() {
                if picked[i] {
                    out.push_str("\n\n");
                    out.push_str(&entry.rendered);
                }
            }
            if let Some(live) = live_section {
                out.push_str("\n\n");
                out.push_str(&live);
            }
        }
        out.push_str(&footer);
        out
    }

    fn recent_context_lines(&self, sid: &str) -> Option<String> {
        let (evs, _) = self.store.events_tail(sid, None, 40).ok()?;
        let mut lines = Vec::new();
        for ev in evs {
            match ev.body {
                EventBody::UserMessage { text, .. } => {
                    let clean = strip_handoff_prefix(&text);
                    if !clean.is_empty() {
                        lines.push(format!("User: {}", truncate(clean, 400)));
                    }
                }
                EventBody::AssistantText { text, .. } => {
                    let t = text.trim();
                    if !t.is_empty() {
                        lines.push(format!("Assistant: {}", truncate(t, 500)));
                    }
                }
                EventBody::ToolCall { name, title, .. } => {
                    lines.push(format!("Tool {name}: {}", truncate(&title, 160)));
                }
                EventBody::Error { message, .. } => {
                    lines.push(format!("Error: {}", truncate(&message, 160)));
                }
                _ => {}
            }
        }
        if lines.is_empty() {
            return None;
        }
        Some(truncate(&lines.join("\n"), 3200))
    }

    pub(super) fn handoff_digest(&self, sid: &str) -> Option<String> {
        let capped = self.recent_context_lines(sid)?;
        Some(format!(
            "<yi-account-handoff>\nThis session switched accounts in place; native tool history was not available on the new account. Continue seamlessly from this recent context without repeating completed work:\n{capped}\n</yi-account-handoff>"
        ))
    }

    pub(super) fn workspace_handoff_digest(&self, sid: &str, note: &str) -> Option<String> {
        let capped = self.recent_context_lines(sid)?;
        Some(format!(
            "<yi-workspace-handoff>\n{note}\nRecent conversation context (continue seamlessly without repeating completed work):\n{capped}\n</yi-workspace-handoff>"
        ))
    }
}

fn truncate_for_side(text: &str, max_chars: usize, parent_id: &str, seq: i64) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{kept}\n... [truncated; call yi_call({{\"action\":\"session.read\",\"args\":{{\"sessionId\":\"{parent_id}\",\"seq\":{seq},\"textOffset\":{max_chars}}}}}) for remainder]")
}

pub(crate) fn strip_handoff_prefix(text: &str) -> &str {
    let mut t = crate::util::strip_leading_tagged_blocks(text, crate::util::SYSTEM_WRAPPER_TAGS);
    while let Some(without_close) = t.strip_suffix("</yi-session-naming>") {
        if let Some(open_idx) = without_close.rfind("<yi-session-naming>") {
            t = without_close[..open_idx].trim();
        } else {
            break;
        }
    }
    t.trim()
}
