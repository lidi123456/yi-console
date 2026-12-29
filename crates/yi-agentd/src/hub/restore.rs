//! Session startup restoration, session creation and handoff, terminal reattach, and external history import.

use super::*;

/// Inherit valid, non-conflicting Client MCP registrations (such as `yi_notes`) from a
/// non-Bot parent session onto a newly created structured MCP-capable side chat, stripping
/// `instructions` so artifact-creation guidance stays scoped to top-level chats.
///
/// Inheritance is skipped when explicitly disabled (`inherit_parent_client_mcp == Some(false)`),
/// when the child is a Bot session, or when the child is a collaboration Worker spawned by an
/// external MCP principal (`ext:*`).
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_side_chat_client_mcp(
    explicit: &[ClientMcp],
    inherit_parent_client_mcp: Option<bool>,
    side_chat: bool,
    mode: SessionMode,
    supports_mcp: bool,
    bot: Option<&BotLink>,
    collab: Option<&yi_proto::CollabWorkerMeta>,
    side_parent: Option<&SessionInfo>,
    settings: &DaemonSettings,
) -> Vec<ClientMcp> {
    let mut out = explicit.to_vec();
    if inherit_parent_client_mcp == Some(false)
        || !side_chat
        || mode != SessionMode::Structured
        || !supports_mcp
        || bot.is_some()
        || collab.is_some_and(|c| c.coordinator_principal_id.starts_with("ext:"))
    {
        return out;
    }
    let Some(parent) = side_parent.filter(|par| par.bot.is_none()) else {
        return out;
    };
    for m in &parent.client_mcp {
        if out.iter().any(|existing| existing.name == m.name) {
            continue;
        }
        if crate::clientmcp::validate(std::slice::from_ref(m), settings).is_err() {
            continue;
        }
        let mut inherited = m.clone();
        inherited.instructions = None;
        out.push(inherited);
    }
    out
}

impl Hub {
    /// After a daemon restart, the old tool processes are all gone, so mark everything exited. Queued messages come
    /// back held (`queue_paused` = restart): what the user meant to send next may no longer fit, so they wait for "resume"
    pub(super) fn restore(&self) {
        let Ok(list) = self.store.load_sessions() else {
            return;
        };
        let mut queues: HashMap<String, VecDeque<Queued>> = self
            .store
            .load_queues()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, items)| serde_json::from_str(&items).ok().map(|q| (id, q)))
            .collect();
        let schedule_counts = self
            .store
            .schedule_counts_by_session()
            .unwrap_or_default();
        let max_seqs = self.store.max_seqs_by_session().ok();
        const REPAIRED_UPDATED_AT_META_KEY: &str = "migration_repaired_updated_at_v1";
        let repaired_updated_at_done = self
            .store
            .meta_get(REPAIRED_UPDATED_AT_META_KEY)
            .ok()
            .flatten()
            .as_deref()
            == Some("1");
        let mut all_saves_ok = true;
        let mut interrupted = vec![];
        let mut map = self.sessions.lock().unwrap();
        let settings = self.settings.read().unwrap().clone();
        for mut info in list {
            // Authoritative counts always come from `session_schedules`, never stale `sessions` JSON.
            let (total_schedules, active_schedules) =
                schedule_counts.get(&info.id).copied().unwrap_or((0, 0));
            info.schedule_count = Some(total_schedules);
            info.active_schedule_count = active_schedules;
            info.model_config_pending = false;
            // Sessions from before the parameter cache (or not started since) take cached parameters; an old
            // `model[k=v,…]` string becomes the base model once its values are populated.
            if info.model_config_options.is_empty() {
                if let Some(agent) = self.agents.resolve_session(&info, &settings) {
                    if agent.model_policy().supports_model_config() {
                        if let Some(options) = info
                            .model
                            .as_deref()
                            .and_then(|m| self.cached_config_for(agent.id(), m))
                        {
                            info.model_config_options = options;
                            info.model = info
                                .model
                                .as_deref()
                                .map(|m| agent.model_policy().normalize_model_id(m).to_string());
                        }
                    }
                }
            }
            let cached_list = if let Some(aid) = info.agent_id() {
                let scope = self.agent_model_scope(&aid, info.account_id.as_deref());
                self.saved_or_fallback_for(&aid, scope.as_deref())
            } else {
                self.saved_or_fallback(
                    info.tool,
                    self.model_scope(info.tool, info.account_id.as_deref(), info.acp_agent_id.as_deref())
                        .as_deref(),
                )
            };
            let clean_effort = self.sanitize_effort_for_info(
                &info,
                info.model.as_deref(),
                info.effort.clone(),
                &cached_list,
            );
            let mut needs_save = false;
            if info.effort != clean_effort {
                info.effort = clean_effort;
                needs_save = true;
            }
            let queue = queues
                .remove(&info.id)
                .filter(|_| info.tool.has_process() && info.mode == SessionMode::Structured)
                .unwrap_or_default();
            info.queued = queue.iter().map(Queued::view).collect();
            // Preserve sequence monotonicity across crashes mid-/clear or mid-rewind so sequence
            // numbers are never reused downward.
            let db_max_seq = match &max_seqs {
                Some(m) => m.get(&info.id).copied().unwrap_or(0),
                None => self.store.max_seq(&info.id).unwrap_or(0),
            };
            let next_last_seq = info.last_seq.max(db_max_seq);
            if next_last_seq != info.last_seq {
                info.last_seq = next_last_seq;
                needs_save = true;
            }
            // A chat turn still running when the daemon stopped was cut off with its process. Terminal sessions in tmux
            // keep running, so only chat mode counts. A session in Starting only had an active turn if `turn.ended_at`
            // is still `None` (persisting `Status::Starting` alone bumps `last_seq` to 1 with no open turn).
            let has_open_turn = info.turn.as_ref().is_some_and(|t| t.ended_at.is_none());
            let cut = info.tool.has_process()
                && info.mode == SessionMode::Structured
                && (matches!(info.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    || (info.status == SessionStatus::Starting && has_open_turn));
            if cut {
                info.restart_interrupted = true;
                interrupted.push(info.id.clone());
            }
            // A hold from before the restart (paused by hand, interrupted, handed off) keeps its reason
            info.queue_paused = if queue.is_empty() {
                None
            } else {
                info.queue_paused.take().or_else(|| Some("restart".to_string()))
            };
            if info.computer_use || info.browser_use || info.browser_profile_id.is_some() {
                info.computer_use = false;
                info.browser_use = false;
                info.browser_profile_id = None;
                needs_save = true;
            }
            if !info.tool.has_process() {
                // Files sessions have no process: always idle
                if info.status != SessionStatus::Idle {
                    info.status = SessionStatus::Idle;
                    needs_save = true;
                }
            } else if info.status != SessionStatus::Exited || cut {
                info.status = SessionStatus::Exited;
                needs_save = true;
            }
            // The process that asked or was busy is gone, and its background tasks with it (they were saved with the
            // info; a resumed tool only sends task_notification for them, not another background_tasks_changed).
            // Clear transient runtime fields and finalize open turns BEFORE persisting to SQLite so a subsequent
            // restart never reloads stale approvals, background tasks, or unclosed turns.
            if info.pending.take().is_some() {
                needs_save = true;
            }
            if info.pending_permissions != 0 {
                info.pending_permissions = 0;
                needs_save = true;
            }
            if !info.background_tasks.is_empty() {
                info.background_tasks.clear();
                needs_save = true;
            }
            if !repaired_updated_at_done || info.updated_at <= 0 {
                match self
                    .store
                    .repaired_updated_at(&info.id, info.created_at, info.updated_at)
                {
                    Ok(Some(repaired)) => {
                        info.updated_at = repaired;
                        needs_save = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        crate::warn!(
                            "failed to check updated_at repair for session {}: {e:#}",
                            info.id
                        );
                        all_saves_ok = false;
                    }
                }
            }
            let stopped = info.updated_at;
            if let Some(t) = &mut info.turn {
                if t.activity.take().is_some() {
                    needs_save = true;
                }
                if t.ended_at.is_none() {
                    t.ended_at = Some(stopped);
                    needs_save = true;
                }
            }
            if needs_save && self.store.save_session(&info).is_err() {
                all_saves_ok = false;
            }
            let rt = new_rt(info);
            *rt.queue.lock().unwrap() = queue;
            let id = rt.info.lock().unwrap().id.clone();
            map.insert(id, Arc::new(rt));
        }
        if !repaired_updated_at_done && all_saves_ok {
            let _ = self.store.meta_set(REPAIRED_UPDATED_AT_META_KEY, "1");
        }
        let mut orphaned_confirms = Vec::new();
        if let Ok(pending) = self.store.load_console_pending_confirms() {
            let mut valid = Vec::new();
            for p in pending {
                if (p.session_id.is_empty() && p.principal_id.is_some())
                    || map.contains_key(&p.session_id)
                {
                    valid.push(p);
                } else {
                    orphaned_confirms.push(p.confirm_id);
                }
            }
            self.console_mcp.load_pending_confirms(valid);
        }
        let cutoff = crate::util::now_ms().saturating_sub(24 * 3600 * 1000);
        let _ = self.store.prune_idempotency(cutoff);
        drop(map);
        for cid in orphaned_confirms {
            if let Err(e) = self.store.delete_console_pending_confirm(&cid) {
                crate::warn!("failed to delete orphaned confirm {cid}: {e}");
            }
        }
        for id in interrupted {
            self.emit_inner(&id, 0, EventBody::Interrupted { reason: "restart".into() }, false, false);
        }
        self.collab.hydrate_from_store(self);
    }

    /// Derive worktree branch naming seed for `Hub::create`:
    /// explicit title wins; otherwise inspect raw `initial_prompt` for console/control slash
    /// semantics first, then strip `<yi-context>` blocks from the extracted naming seed only.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn derive_create_auto_rename_seed(
        &self,
        title: Option<&str>,
        initial_prompt: Option<&str>,
        mode: SessionMode,
        agent: Option<&dyn crate::agents::AiAgent>,
        cwd: &str,
        resolved_account_id: Option<&str>,
        cache_scope: Option<&str>,
    ) -> Option<String> {
        let clean_seed = |raw: &str| -> Option<String> {
            let stripped = crate::store::strip_all_yi_context_blocks(raw);
            let t = stripped.trim();
            (!t.is_empty()).then(|| t.to_string())
        };
        title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let prompt = initial_prompt?;
                // Parse slash commands on the raw unstripped prompt first so a `<yi-context>` block
                // followed by `/subagent` is never misidentified as a leading slash command.
                if mode == SessionMode::Structured {
                    if let Some((_, body)) = crate::console_mcp::commands::match_command(prompt) {
                        return clean_seed(body);
                    }
                }
                if let (Some(ag), Some(tok)) = (agent, leading_slash_token(prompt)) {
                    let is_skill = self.is_skill_name_for_draft(
                        ag,
                        cwd,
                        resolved_account_id,
                        cache_scope,
                        tok,
                    );
                    if ag.classify_slash_input(prompt, is_skill).is_control_slash {
                        return None;
                    }
                }
                clean_seed(prompt)
            })
    }

    pub fn create(self: &Arc<Self>, p: CreateParams) -> Result<SessionInfo> {
        let raw_target = p
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(p.tool.trim());
        let inherited_acp_slug = p
            .acp_agent_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (raw_target == "acp")
                    .then(|| {
                        p.parent_id
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .and_then(|pid| self.info(pid).ok())
                            .and_then(|par| par.agent_id())
                            .and_then(|id| id.custom_acp_slug().map(str::to_string))
                    })
                    .flatten()
            });
        if raw_target == "acp" && inherited_acp_slug.is_none() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "acp.agentRequired",
                "Missing custom ACP agent ID",
            )
            .into());
        }
        let session_kind = SessionKind::parse(raw_target, inherited_acp_slug.as_deref())
            .map_err(|_| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.unknownTool",
                    format!("Unknown tool: {raw_target}"),
                )
                .param("tool", raw_target)
                .param("agent", raw_target)
            })?;
        let (tool, acp_agent_id) = match &session_kind {
            SessionKind::Shell => (ToolKind::Shell, None),
            SessionKind::Files => (ToolKind::Files, None),
            SessionKind::Browser => (ToolKind::Browser, None),
            SessionKind::Agent(id) => (
                id.legacy_tool_fallback(),
                id.custom_acp_slug().map(str::to_string),
            ),
        };
        let settings_snap = self.settings.read().unwrap().clone();
        let (agent, acp_agent_name) = match &session_kind {
            SessionKind::Agent(agent_id) => {
                let resolved_agent = self.agents.resolve(agent_id, &settings_snap).ok_or_else(|| {
                    if let Some(slug) = agent_id.custom_acp_slug() {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "acp.agentNotFound",
                            format!("Custom ACP agent not found: {slug}"),
                        )
                        .param("name", slug)
                    } else {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "session.unknownTool",
                            format!("Unknown tool: {}", agent_id.as_str()),
                        )
                        .param("tool", agent_id.as_str())
                        .param("agent", agent_id.as_str())
                    }
                })?;
                let custom_name = agent_id
                    .is_custom_acp()
                    .then(|| resolved_agent.display_name().to_string());
                (Some(resolved_agent), custom_name)
            }
            SessionKind::Shell | SessionKind::Files | SessionKind::Browser => (None, None),
        };
        let mode = match &session_kind {
            SessionKind::Shell => SessionMode::Terminal,
            SessionKind::Files | SessionKind::Browser => SessionMode::Structured,
            SessionKind::Agent(_) => p.mode.unwrap_or(SessionMode::Structured),
        };
        if let Some(ref a) = agent {
            a.validate_create(mode, &settings_snap)?;
        }
        let cwd = if session_kind == SessionKind::Browser && p.cwd.trim().is_empty() {
            crate::paths::home()
        } else {
            crate::paths::expand(&p.cwd)
        };
        if !cwd.is_dir() {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "fs.dirNotFound",
                format!("Directory not found: {}", cwd.display()),
            )
            .param("path", cwd.display().to_string())
            .into());
        }
        let supports_mcp = agent
            .as_ref()
            .is_some_and(|a| a.capabilities(&settings_snap).mcp);
        if !p.client_mcp.is_empty() {
            if mode != SessionMode::Structured || !supports_mcp {
                return Err(AppError::unsupported("clientMcp.chatModeOnly", "Client MCP can only be used in AI chat mode").into());
            }
            crate::clientmcp::validate(&p.client_mcp, &settings_snap)?;
        }
        if p.computer_use && (mode != SessionMode::Structured || !supports_mcp) {
            return Err(AppError::unsupported("computerUse.chatModeOnly", "Computer Use is only supported in AI chat mode").into());
        }
        if p.browser_use && (mode != SessionMode::Structured || !supports_mcp) {
            return Err(AppError::unsupported("browser.chatModeOnly", "AI Browser is only supported in AI chat mode").into());
        }
        if p.bot.is_some() && (mode != SessionMode::Structured || !supports_mcp) {
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.toolUnsupported",
                format!(
                    "Bot and task sessions require an AI agent with MCP enabled: {}",
                    session_kind.as_str()
                ),
            )
            .param("tool", session_kind.as_str())
            .into());
        }
        let prompt_text = p.prompt.as_deref().filter(|s| !s.trim().is_empty());
        let pending_text = p.pending_prompt.as_deref().filter(|s| !s.trim().is_empty());
        if prompt_text.is_some() && pending_text.is_some() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.conflictingPrompts",
                "Cannot specify both prompt and pendingPrompt",
            )
            .into());
        }
        if pending_text.is_some() && !p.images.is_empty() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.pendingPromptWithImages",
                "Cannot attach images with deferred pendingPrompt",
            )
            .into());
        }
        let is_top_resume = !p.side_chat
            && p.review.is_none()
            && p.parent_id.as_deref().is_none_or(|s| s.trim().is_empty())
            && p.handoff_from.as_deref().is_none_or(|s| s.trim().is_empty());
        if is_top_resume {
            if let Some(rid) = p.resume_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let import_agent_key = session_kind.as_str().to_string();
                if let Some(existing_id) = self
                    .imported_external_ids()
                    .get(&(import_agent_key, rid.to_string()))
                    .cloned()
                {
                    if let Ok(rt) = self.get(&existing_id) {
                        let should_resume = {
                            let info = rt.info.lock().unwrap();
                            info.status == SessionStatus::Exited || info.status == SessionStatus::Error
                        };
                        if should_resume && self.running_tx(&rt).is_none() {
                            self.resume(&existing_id, p.cols.unwrap_or(120), p.rows.unwrap_or(32))?;
                        }
                    }
                    return self.info(&existing_id);
                }
            }
        }
        // --- Zero-side-effect read-only pre-validation phase ---
        // Validate explicit account existence via `resolve_id` (without touching profile files or
        // activating host accounts), resolve side-chat / worktree eligibility, and authorize any
        // initial internal console slash command BEFORE any account activation, history copy,
        // worktree creation, SQLite write, or process launch.
        let readonly_acc = match agent.as_deref() {
            Some(ag) => Some(self.resolve_command_account_readonly(ag, p.account_id.as_deref())?),
            None => None,
        };
        let side_chat = p.side_chat || (p.review.is_some() && p.parent_id.as_deref().is_some_and(|s| !s.trim().is_empty()));
        let mut side_parent: Option<SessionInfo> = None;
        if side_chat {
            if mode != SessionMode::Structured || agent.is_none() {
                return Err(AppError::unsupported("session.sideChatAiOnly", "Side chat is only supported in AI chat mode").into());
            }
            if let Some(pid) = p.parent_id.as_deref().filter(|s| !s.trim().is_empty()) {
                let parent = self
                    .info(pid)
                    .map_err(|_| AppError::coded(error_codes::NOT_FOUND, "session.parentNotFound", "Parent session not found"))?;
                if parent.side_chat {
                    return Err(AppError::unsupported("session.sideChatNoNesting", "Cannot create a nested side chat inside another side chat").into());
                }
                side_parent = Some(parent);
            }
        }
        if p.worktree {
            let allow_collab_wt = p.collab.is_some() && side_chat && p.review.is_none();
            if mode != SessionMode::Structured
                || agent.is_none()
                || p.review.is_some()
                || (!allow_collab_wt && (side_chat || p.parent_id.is_some()))
            {
                return Err(AppError::unsupported(
                    "worktree.topLevelChatOnly",
                    "Only top-level AI chat sessions can use an isolated worktree",
                )
                .into());
            }
        }
        let effective_permission_mode = p.permission_mode.clone().filter(|m| {
            agent
                .as_ref()
                .map(|a| a.permission_modes(mode))
                .unwrap_or(&[])
                .contains(&m.as_str())
        });
        let initial_prompt = prompt_text.or(pending_text);
        if mode == SessionMode::Structured {
            if let Some(prompt) = initial_prompt {
                let candidate_info = SessionInfo {
                    id: String::new(),
                    agent: session_kind.agent_id().cloned(),
                    tool,
                    mode,
                    cwd: cwd.display().to_string(),
                    title: String::new(),
                    title_auto: false,
                    status: SessionStatus::Idle,
                    external_id: None,
                    created_at: 0,
                    updated_at: 0,
                    last_process_error_at: None,
                    last_seq: 0,
                    pending_permissions: 0,
                    usage: Usage::default(),
                    model_config_pending: false,
                    model_config_options: vec![],
                    model: None,
                    command: None,
                    context_percent: None,
                    permission_mode: effective_permission_mode.clone(),
                    effort: None,
                    pinned: false,
                    queued: vec![],
                    queue_paused: None,
                    restart_interrupted: false,
                    background_tasks: vec![],
                    parent_id: p.parent_id.clone(),
                    workspace_dir: p.workspace_dir.clone().filter(|s| !s.trim().is_empty()),
                    side_chat,
                    synced_users: None,
                    auto_resume: None,
                    auto_resume_paused: None,
                    limit_hits: 0,
                    computer_use: p.computer_use,
                    browser_use: p.browser_use,
                    browser_profile_id: None,
                    pending: None,
                    turn: None,
                    bot: p.bot.clone(),
                    client_mcp: vec![],
                    append_system_prompt: None,
                    account_id: readonly_acc.as_ref().and_then(|a| a.resolved_account_id.clone()),
                    account_label: None,
                    checkpoints: vec![],
                    review: p.review.clone(),
                    collab: p.collab.clone(),
                    worktree: None,
                    browser: None,
                    acp_agent_id: acp_agent_id.clone(),
                    acp_agent_name: acp_agent_name.clone(),
                    ai_dispatched: p.ai_dispatched,
                    user_taken_over: false,
                    active_schedule_count: 0,
                    schedule_count: None,
                };
                self.check_console_slash_command(&candidate_info, prompt)?;
            }
        }
        // --- Side-effect execution phase ---
        let (account_id, account_label, target_dir) = if let Some(ref ag) = agent.as_ref().filter(|a| a.accounts().is_some()) {
            let aid_id = ag.id();
            match p.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(req_id) => {
                    let acc = self
                        .accounts
                        .resolve_exact(aid_id, req_id)
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::NOT_FOUND,
                                "account.selectedNotFound",
                                format!("Selected account not found: {req_id}"),
                            )
                            .param("id", req_id)
                        })?;
                    if acc.isolation == AccountIsolation::HostActive {
                        let outcome = self.accounts.activate(aid_id, &acc.id)?;
                        if outcome.host_switched {
                            if let Some(stored) = self.accounts.get_stored(aid_id, &acc.id) {
                                self.sync_other_host_sessions(aid_id, None, &stored, "host_switched");
                            }
                            self.publish_accounts_updated(aid_id, Some(acc.id.clone()));
                        }
                    }
                    (Some(acc.id), Some(acc.label), acc.data_dir)
                }
                None => match self.accounts.resolve(aid_id, None) {
                    Some(acc) => (Some(acc.id), Some(acc.label), acc.data_dir),
                    None => (None, None, None),
                },
            }
        } else {
            (None, None, None)
        };
        if let (Some(rid), Some(aid), Some(ag)) = (
            p.resume_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            &account_id,
            agent.as_ref(),
        ) {
            if let Some(hist) = ag.history() {
                if hist.supports_account_history_copy()
                    && target_dir.is_some()
                    && !hist.session_exists(rid, target_dir.as_deref())
                {
                    let src_path = hist.session_file(rid, None);
                    self.accounts
                        .copy_session_history_from_path(ag.id(), src_path.as_deref(), aid, rid)
                        .map_err(|e| {
                            AppError::i18n(
                                "account.copySessionFailed",
                                format!("Failed to copy {} session to selected account: {e:#}", ag.id().as_str()),
                            )
                            .param("tool", ag.id().as_str())
                            .param("agent", ag.id().as_str())
                            .param_cause("cause", error_detail_of(&e), format!("{e:#}"))
                        })?;
                }
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let auto_rename_seed = self.derive_create_auto_rename_seed(
            p.title.as_deref(),
            initial_prompt,
            mode,
            agent.as_deref(),
            &cwd.to_string_lossy(),
            readonly_acc.as_ref().and_then(|a| a.resolved_account_id.as_deref()),
            readonly_acc.as_ref().and_then(|a| a.cache_scope.as_deref()),
        );
        let created_worktree = p.worktree;
        let (cwd, session_worktree) = if p.worktree {
            let settings = self.settings.read().unwrap().clone();
            let wt_root = crate::gitops::worktree_root(&settings);
            let codename_style = crate::gitops::effective_worktree_codename_style(&settings);
            let cwd_str = cwd.to_string_lossy().to_string();
            let explicit_wt_branch = p.worktree_branch.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let folder_name = explicit_wt_branch
                .and_then(|b| crate::gitops::sanitize_worktree_folder_name(&wt_root, &cwd_str, b))
                .unwrap_or_else(|| {
                    crate::gitops::pick_worktree_codename(&wt_root, &cwd_str, &id, codename_style)
                });
            let (auto_branch, wt_temp) = plan_session_worktree_naming(
                &settings,
                explicit_wt_branch,
                auto_rename_seed.as_deref(),
            );
            let (wt_path, wt_meta) = crate::gitops::worktree_add_session(
                &wt_root,
                &cwd_str,
                &folder_name,
                explicit_wt_branch,
                auto_branch.as_deref(),
                p.worktree_base.as_deref(),
                wt_temp,
            )?;
            (PathBuf::from(wt_path), Some(wt_meta))
        } else {
            let detected = if mode == SessionMode::Structured
                && tool.has_process()
                && tool != ToolKind::Shell
                && p.review.is_none()
                && ((!side_chat && p.parent_id.is_none()) || p.collab.is_some())
            {
                crate::gitops::detect_existing_worktree(&cwd.to_string_lossy())
            } else {
                None
            };
            (cwd, detected)
        };
        let cleanup_new_wt = |created: bool, wt_dir: &Path| {
            if created {
                let wt_root = crate::gitops::worktree_root(&self.settings.read().unwrap());
                crate::gitops::worktree_remove_best_effort(&wt_root, &wt_dir.to_string_lossy(), true, true);
            }
        };
        if p.computer_use {
            if let Err(e) = self.desktop.configure(&id) {
                cleanup_new_wt(created_worktree, &cwd);
                return Err(e);
            }
        }
        let mut initial_ai_profile_id: Option<String> = None;
        if p.browser_use {
            let settings = self.settings.read().unwrap().clone();
            let res = if let Some(parent) = side_parent.as_ref().filter(|par| par.tool == ToolKind::Browser) {
                let meta = parent
                    .browser
                    .as_ref()
                    .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
                if meta.engine != BrowserEngine::Cdp {
                    Err(AppError::unsupported(
                        "browser.switchToCdpForAskAi",
                        "Switch the browser session to Host Chrome (CDP) mode before starting Ask AI",
                    )
                    .into())
                } else {
                    initial_ai_profile_id = Some(meta.profile_id.clone());
                    self.browsers
                        .configure_container(&parent.id, &meta.profile_id, &settings)
                        .and_then(|_| self.browsers.configure_shared(&id, &parent.id, &settings))
                }
            } else {
                match self.resolve_ai_browser_profile(p.browser_profile_id.as_deref()) {
                    Ok(prof) => {
                        initial_ai_profile_id = prof.as_ref().map(|x| x.id.clone());
                        self.browsers
                            .configure_with_profile(&id, prof.as_ref().map(|x| x.id.as_str()), &settings)
                    }
                    Err(e) => Err(e),
                }
            };
            if let Err(e) = res {
                let _ = self.desktop.change(&id, "stop");
                cleanup_new_wt(created_worktree, &cwd);
                return Err(e);
            }
        }
        let now = now_ms();
        let browser_meta = if tool == ToolKind::Browser {
            let color = normalize_browser_color(p.browser_color.as_deref());
            let initial_url = p.browser_url.as_deref().unwrap_or("").trim().to_string();
            let persist = p.browser_persist.unwrap_or(true);
            let prof = if let Some(req_pid) = p.browser_profile_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if !crate::browser::is_safe_profile_id(req_pid) {
                    return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
                }
                self.store
                    .get_browser_profile(req_pid)?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "browser.profileNotFound",
                            format!("Browser container not found: {req_pid}"),
                        )
                        .param("id", req_pid)
                    })?
            } else {
                let pid = format!("bp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
                let name = p
                    .browser_profile_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| url_host_label(&initial_url))
                    .or_else(|| p.title.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                    .unwrap_or_else(|| {
                        let count = self.store.list_browser_profiles().map(|v| v.len() + 1).unwrap_or(1);
                        format!("Container {count}")
                    });
                let prof = BrowserProfile {
                    id: pid.clone(),
                    name,
                    color,
                    is_default: false,
                    created_at: now,
                    updated_at: now,
                };
                if let Some(src) = p.browser_clone_from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !crate::browser::is_safe_profile_id(src) || self.store.get_browser_profile(src)?.is_none() {
                        return Err(AppError::coded(
                            error_codes::NOT_FOUND,
                            "browser.cloneSourceNotFound",
                            format!("Source container to clone not found: {src}"),
                        )
                        .param("id", src)
                        .into());
                    }
                    crate::browser::clone_container_dir(src, &pid)?;
                }
                self.store.save_browser_profile(&prof)?;
                prof
            };
            Some(BrowserSessionMeta {
                profile_id: prof.id,
                profile_name: prof.name,
                color: prof.color,
                // Default to Native locally so Windows desktop gets zero-latency WebView2;
                // remote peers pass/enforce Cdp in `server.rs`.
                engine: p.browser_engine.unwrap_or(BrowserEngine::Native),
                tabs: vec![BrowserTabState {
                    id: "tab-1".into(),
                    url: initial_url,
                    title: String::new(),
                }],
                active_tab: Some("tab-1".into()),
                persist,
            })
        } else {
            None
        };
        // Dynamic model config (e.g. legacy `model[k=v,…]` strings): split into base model and cached options,
        // then overlay explicit parameter choices from the new-session form.
        let supports_model_config = agent
            .as_ref()
            .is_some_and(|a| a.model_policy().supports_model_config());
        let mut config = if supports_model_config {
            agent
                .as_ref()
                .and_then(|a| p.model.as_deref().and_then(|m| self.cached_config_for(a.id(), m)))
        } else {
            None
        };
        for o in config.iter_mut().flatten() {
            if let Some(v) = p.model_config.get(&o.id).filter(|v| o.options.iter().any(|c| &c.value == *v)) {
                o.current_value = v.clone();
            }
        }
        let model = p
            .model
            .as_deref()
            .map(|m| {
                agent
                    .as_ref()
                    .map(|a| a.model_policy().normalize_model_id(m))
                    .unwrap_or(m)
            })
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        let init_models = if let Some(ref ag) = agent {
            let scope = self.agent_model_scope(ag.id(), account_id.as_deref());
            self.saved_or_fallback_for(ag.id(), scope.as_deref())
        } else {
            self.saved_or_fallback(
                tool,
                self.model_scope(tool, account_id.as_deref(), acp_agent_id.as_deref()).as_deref(),
            )
        };
        let effort = self.sanitize_effort_for_agent(
            agent.as_ref().map(|a| a.id()),
            model.as_deref(),
            p.effort.clone(),
            &init_models,
        );
        let title = p
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| browser_meta.as_ref().map(|b| b.profile_name.clone()))
            .unwrap_or_default();
        let client_mcp = resolve_side_chat_client_mcp(
            &p.client_mcp,
            p.inherit_parent_client_mcp,
            side_chat,
            mode,
            supports_mcp,
            p.bot.as_ref(),
            p.collab.as_ref(),
            side_parent.as_ref(),
            &settings_snap,
        );
        let info = SessionInfo {
            id,
            agent: session_kind.agent_id().cloned(),
            tool,
            mode,
            cwd: cwd.display().to_string(),
            title,
            title_auto: false,
            status: if tool.has_process() { SessionStatus::Starting } else { SessionStatus::Idle },
            external_id: if tool.has_process() { p.resume_id.clone() } else { None },
            created_at: now,
            updated_at: now,
            last_process_error_at: None,
            last_seq: 0,
            pending_permissions: 0,
            usage: Usage::default(),
            model_config_pending: supports_model_config && mode == SessionMode::Structured && model.is_some() && config.is_none(),
            model_config_options: config.unwrap_or_default(),
            model,
            command: p.command.clone(),
            context_percent: None,
            permission_mode: effective_permission_mode,
            effort,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: p.parent_id.clone(),
            workspace_dir: p.workspace_dir.clone().filter(|s| !s.trim().is_empty()),
            side_chat,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: p.computer_use,
            browser_use: p.browser_use,
            browser_profile_id: initial_ai_profile_id,
            pending: None,
            turn: None,
            bot: p.bot.clone(),
            client_mcp,
            append_system_prompt: p.append_system_prompt.clone().filter(|s| !s.trim().is_empty()),
            account_id,
            account_label,
            checkpoints: vec![],
            review: p.review.clone(),
            collab: p.collab.clone(),
            worktree: session_worktree.clone(),
            browser: browser_meta,
            acp_agent_id,
            acp_agent_name,
            ai_dispatched: p.ai_dispatched,
            user_taken_over: false,
            active_schedule_count: 0,
            schedule_count: Some(0),
        };
        if let Err(e) = self.store.save_session(&info) {
            if p.computer_use {
                let _ = self.desktop.change(&info.id, "stop");
            }
            if p.browser_use {
                let _ = self.browsers.change(&info.id, "stop");
            }
            cleanup_new_wt(created_worktree, &cwd);
            return Err(e);
        }
        let rt = Arc::new(new_rt(info.clone()));
        self.sessions
            .lock()
            .unwrap()
            .insert(info.id.clone(), rt.clone());
        if info.computer_use {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let warm_hub = self.clone();
                handle.spawn(async move {
                    warm_hub.desktop.warmup().await;
                });
            }
        }
        if info.worktree.as_ref().is_some_and(|w| w.temporary_branch) {
            let settings = self.settings.read().unwrap().clone();
            if crate::gitops::effective_worktree_naming_mode(&settings) == WorktreeNamingMode::BackgroundCli {
                if let Some(seed) = auto_rename_seed.as_deref() {
                    self.maybe_auto_rename_worktree(&info.id, seed);
                }
            }
        }
        if !tool.has_process() {
            self.broadcast_updated(&info);
            return Ok(info);
        }

        // Continuing a history session: for agents readable offline, import the history into the event log first;
        // for those that aren't, let the adapter replay it on session/load.
        let mut replay = p.resume_id.is_some();
        if let (Some(rid), Some(hist)) = (&p.resume_id, agent.as_ref().and_then(|a| a.history())) {
            if mode == SessionMode::Structured && hist.offline_readable() {
                if let Ok(evs) = hist.read_offline(rid, target_dir.as_deref()) {
                    for ev in evs {
                        self.emit(&info.id, 0, ev);
                    }
                    replay = false;
                }
            }
        }

        // Announce the session only once launch has opened its command channel: the frontend mounts a terminal on this
        // broadcast and sends pty.resize at once. Announced earlier, that resize could arrive before the channel existed,
        // was dropped ("not running"), and the shell only started after start_when_sized's 3 s timeout
        let started = self
            .spec_for(&info, replay, p.cols.unwrap_or(120), p.rows.unwrap_or(32))
            .and_then(|spec| self.launch(&rt, spec));
        if started.is_err() && (p.computer_use || p.browser_use) {
            self.revoke_desktop(&info.id);
        }
        {
            let _persist = rt.persist_lock.lock().unwrap();
            if !rt.deleted.load(Ordering::Acquire) {
                self.broadcast_updated(&rt.info.lock().unwrap());
            }
        }
        started?;
        if p.computer_use {
            self.desktop_event(
                &info.id,
                EventBody::ComputerUse {
                    action_id: uuid::Uuid::new_v4().to_string(),
                    tool: "enable".into(),
                    status: "control".into(),
                    message: String::new(),
                    duration_ms: 0,
                    images: vec![],
                },
            );
        }
        if p.browser_use {
            self.desktop_event(&info.id, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: "enable".into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
        }
        let from = p
            .handoff_from
            .filter(|f| *f != info.id)
            .and_then(|f| self.get(&f).ok().map(|rt| (f, rt)));
        if let Some((fid, frt)) = &from {
            let (from_agent, tool, acp_id) = {
                let fi = frt.info.lock().unwrap();
                (fi.agent_id(), fi.tool, fi.acp_agent_id.clone())
            };
            let ev = match from_agent {
                Some(aid) => EventBody::handoff(fid.clone(), aid, false),
                None => EventBody::handoff_legacy(fid.clone(), tool, acp_id.as_deref(), false),
            };
            self.emit(&info.id, 0, ev);
            // The new tool reads the original conversation through yi_session; the hand-off itself is the user's grant.
            // Written before the first message is sent, so the first turn can already call session_read
            if let Err(e) = crate::session_mcp::grant(self, &info.id, fid) {
                crate::warn!("failed to transfer session read access {fid} -> {}: {e}", info.id);
            }
        }
        if info.side_chat
            && info.review.is_none()
            && info.parent_id.is_some()
            && crate::capabilities::policy::allows_parent_context_injection(&info)
        {
            rt.turn.lock().unwrap().side_context_pending = true;
        }
        let images = if mode == SessionMode::Structured { p.images } else { vec![] };
        match p.prompt.filter(|s| !s.trim().is_empty()) {
            Some(prompt) => self.send(&info.id, &prompt, images, false, None)?,
            None if !images.is_empty() => self.send(&info.id, "", images, false, None)?,
            None => {}
        }
        if let Some((fid, frt)) = from {
            self.hand_over(&fid, &frt, &info);
        }
        Ok(self.info(&info.id)?)
    }

    /// Continue with another tool: the original session stops waiting to continue by itself, its queued messages move
    /// to the new session (held there, since its first turn only reports back), and it records where the work went
    pub(super) fn hand_over(self: &Arc<Self>, from: &str, frt: &Arc<SessionRt>, to: &SessionInfo) {
        self.cancel_resume(from, "handoff");
        self.clear_auto_resume_paused(from);
        let items: Vec<Queued> = frt
            .queue
            .lock()
            .unwrap()
            .drain(..)
            .filter(|it| it.origin.as_deref() != Some(crate::scheduler::SCHEDULE_ORIGIN))
            .collect();
        self.sync_queue(frt);
        if let (false, Ok(rt)) = (items.is_empty(), self.get(&to.id)) {
            let dst = uploads_dir(&to.id);
            let _ = std::fs::create_dir_all(&dst);
            for r in items.iter().flat_map(|it| &it.images) {
                let src = uploads_dir(from).join(&r.id);
                if std::fs::rename(&src, dst.join(&r.id)).is_err() && std::fs::copy(&src, dst.join(&r.id)).is_ok() {
                    let _ = std::fs::remove_file(&src);
                }
            }
            rt.queue.lock().unwrap().extend(items);
            self.set_queue_paused(&rt, Some("handoff"));
            self.sync_queue(&rt);
        }
        let ev = match to.agent_id() {
            Some(aid) => EventBody::handoff(to.id.clone(), aid, true),
            None => EventBody::handoff_legacy(to.id.clone(), to.tool, to.acp_agent_id.as_deref(), true),
        };
        self.emit(from, 0, ev);
    }

    /// Return whether an external-ID session still needs ACP/adapter-side history replay on next structured launch:
    /// covers silent-imported ACP sessions before first launch (`last_seq == 0`), offline-empty imports,
    /// and ACP sessions whose prior `session/load` recorded only an error with 0 user messages.
    pub(super) fn needs_history_replay(&self, info: &SessionInfo) -> bool {
        if info.mode != SessionMode::Structured
            || !info.tool.has_process()
            || info.tool == ToolKind::Shell
            || info.external_id.is_none()
        {
            return false;
        }
        if info.last_seq == 0 {
            return true;
        }
        let settings = self.settings.read().unwrap().clone();
        let replay_when_empty = self
            .agents
            .resolve_session(info, &settings)
            .and_then(|a| a.history().map(|h| h.needs_replay_when_empty()))
            .unwrap_or(true);
        replay_when_empty && self.store.count_user_messages(&info.id).is_ok_and(|n| n == 0)
    }

    /// After a daemon restart, reattach terminal sessions still alive in tmux
    pub fn reattach_terminals(self: &Arc<Self>) {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let ids: Vec<String> = list
            .into_iter()
            .filter_map(|rt| {
                let i = rt.info.lock().unwrap();
                (i.mode == SessionMode::Terminal || i.tool == ToolKind::Shell).then(|| i.id.clone())
            })
            .collect();
        for id in ids {
            if crate::tmux::alive(&crate::tmux::session_name(&id)) {
                crate::info!("attached to tmux terminal session {id}");
                if let Err(e) = self.resume(&id, 120, 32) {
                    crate::warn!("failed to attach terminal session {id}: {e}");
                }
            }
        }
    }

    /// Record the tool's own session id (used to resume when terminal mode restarts)
    pub fn set_external_id(&self, id: &str, ext: &str) {
        let Ok(rt) = self.get(id) else { return };
        self.persist_info_best_effort(&rt, |i| {
            i.external_id = Some(ext.to_string());
            true
        });
    }

    /// Map `(agent_key, external_id) -> session_id` for all active non-deleted top-level sessions.
    pub fn imported_external_ids(&self) -> HashMap<(String, String), String> {
        let mut out = HashMap::new();
        let sessions = self.sessions.lock().unwrap();
        for rt in sessions.values() {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let info = rt.info.lock().unwrap();
            if info.parent_id.is_some() || info.side_chat {
                continue;
            }
            if let Some(ext) = info.external_id.as_deref().filter(|s| !s.is_empty()) {
                out.insert((info.session_kind_str(), ext.to_string()), info.id.clone());
            }
        }
        out
    }

    /// Serialize concurrent imports / `create(resumeId)` for the same `(agent_key, external_id)`.
    pub(crate) async fn lock_external_import(
        &self,
        agent_key: &str,
        ext_id: &str,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let key = (agent_key.trim().to_string(), ext_id.trim().to_string());
        let mutex = {
            let mut locks = self.import_locks.lock().unwrap();
            if locks.len() > 64 {
                locks.retain(|_, v| Arc::strong_count(v) > 1);
            }
            locks
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        mutex.lock_owned().await
    }

    /// Import one or more external tool sessions silently (`launch: false`, zero process spawns)
    /// or import and immediately start (`launch: true`). Deduplicates idempotently by `(tool, external_id)`.
    pub async fn import_history(
        self: &Arc<Self>,
        items: Vec<HistoryImportItem>,
        launch: bool,
    ) -> HistoryImportResponse {
        let mut results = Vec::with_capacity(items.len());
        let mut imported = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;

        for item in items {
            let item_agent = item.agent_id();
            let tool = item.tool;
            let ext_id = item.id.trim().to_string();
            match self.import_one_history(item, launch).await {
                Ok((session_id, already_existed)) => {
                    if already_existed {
                        skipped += 1;
                    } else {
                        imported += 1;
                    }
                    results.push(HistoryImportResultItem {
                        agent: item_agent,
                        tool,
                        external_id: ext_id,
                        session_id,
                        already_existed,
                        error: None,
                        error_detail: None,
                    });
                }
                Err(e) => {
                    failed += 1;
                    results.push(HistoryImportResultItem {
                        agent: item_agent,
                        tool,
                        external_id: ext_id,
                        session_id: String::new(),
                        already_existed: false,
                        error: Some(format!("{e:#}")),
                        error_detail: error_detail_of(&e),
                    });
                }
            }
        }

        HistoryImportResponse {
            results,
            imported,
            skipped,
            failed,
        }
    }

    async fn import_one_history(
        self: &Arc<Self>,
        item: HistoryImportItem,
        launch: bool,
    ) -> Result<(String, bool)> {
        let tool = item.tool;
        let settings = self.settings.read().unwrap().clone();
        let agent = item
            .agent
            .as_ref()
            .and_then(|aid| self.agents.resolve(aid, &settings))
            .or_else(|| self.agents.resolve_legacy(tool, None, &settings))
            .filter(|a| a.history().is_some_and(|h| h.supports_import()))
            .ok_or_else(|| {
                AppError::unsupported(
                    "history.toolUnsupported",
                    "This tool does not support importing history",
                )
            })?;
        let ext_id = item.id.trim().to_string();
        if ext_id.is_empty() {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "history.missingExternalId", "Missing external session ID").into());
        }

        let import_agent_key = agent.id().as_str().to_string();
        let _import_guard = self.lock_external_import(&import_agent_key, &ext_id).await;

        // Idempotent deduplication by `(agent_key, external_id)` across active top-level sessions
        if let Some(existing_id) = self.imported_external_ids().get(&(import_agent_key, ext_id.clone())).cloned() {
            if launch {
                if let Ok(rt) = self.get(&existing_id) {
                    let should_resume = {
                        let info = rt.info.lock().unwrap();
                        info.status == SessionStatus::Exited || info.status == SessionStatus::Error
                    };
                    if should_resume && self.running_tx(&rt).is_none() {
                        self.resume(&existing_id, 120, 32)?;
                    }
                }
            }
            return Ok((existing_id, true));
        }

        let mode = item.mode.unwrap_or(SessionMode::Structured);
        let raw_cwd = if item.cwd.trim().is_empty() {
            crate::paths::home()
        } else {
            crate::paths::expand(item.cwd.trim())
        };
        let cwd_str = raw_cwd.display().to_string();

        let (account_id, account_label, target_dir) = match item.account_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(aid) => match self.accounts.resolve_exact(agent.id(), aid) {
                Some(acc) => (Some(acc.id), Some(acc.label), acc.data_dir),
                None => {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "account.selectedNotFound",
                        format!("Selected account not found: {aid}"),
                    )
                    .param("id", aid)
                    .into());
                }
            },
            None => match self.accounts.resolve(agent.id(), None) {
                Some(acc) => (Some(acc.id), Some(acc.label), acc.data_dir),
                None => (None, None, None),
            },
        };

        if let (Some(ref aid), Some(hist)) = (&account_id, agent.history()) {
            if hist.supports_account_history_copy()
                && target_dir.is_some()
                && !hist.session_exists(&ext_id, target_dir.as_deref())
            {
                let src_path = hist.session_file(&ext_id, None);
                self.accounts
                    .copy_session_history_from_path(agent.id(), src_path.as_deref(), aid, &ext_id)
                    .map_err(|e| {
                        AppError::i18n(
                            "account.copySessionFailed",
                            format!("Failed to copy {} session to selected account: {e:#}", agent.id().as_str()),
                        )
                        .param("tool", agent.id().as_str())
                        .param("agent", agent.id().as_str())
                        .param_cause("cause", error_detail_of(&e), format!("{e:#}"))
                    })?;
            }
        }

        let session_worktree = if mode == SessionMode::Structured && raw_cwd.is_dir() {
            crate::gitops::detect_existing_worktree(&cwd_str)
        } else {
            None
        };

        let offline_evs = if mode == SessionMode::Structured
            && agent.history().is_some_and(|h| h.offline_readable())
        {
            let ext_clone = ext_id.clone();
            let td_clone = target_dir.clone();
            let agent_clone = agent.clone();
            tokio::task::spawn_blocking(move || {
                agent_clone
                    .history()
                    .map(|h| h.read_offline(&ext_clone, td_clone.as_deref()))
                    .unwrap_or_else(|| Ok(vec![]))
            })
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default()
        } else {
            vec![]
        };

        let orig_ts = item.updated_at.filter(|&t| t > 0).unwrap_or_else(now_ms);
        let id = uuid::Uuid::new_v4().to_string();
        let last_seq = offline_evs.len() as i64;
        let info = SessionInfo {
            id: id.clone(),
            agent: item.agent.or_else(|| AgentId::from_tool_kind(tool, None)),
            tool,
            mode,
            cwd: cwd_str,
            title: item.title.unwrap_or_default(),
            title_auto: false,
            status: if launch { SessionStatus::Starting } else { SessionStatus::Exited },
            external_id: Some(ext_id),
            created_at: orig_ts,
            updated_at: if launch { now_ms() } else { orig_ts },
            last_process_error_at: None,
            last_seq,
            pending_permissions: 0,
            usage: Usage::default(),
            model_config_pending: false,
            model_config_options: vec![],
            model: None,
            command: None,
            context_percent: None,
            permission_mode: Some("default".into()),
            effort: None,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: None,
            workspace_dir: None,
            side_chat: false,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
            browser_profile_id: None,
            pending: None,
            turn: None,
            bot: None,
            client_mcp: vec![],
            append_system_prompt: None,
            account_id,
            account_label,
            checkpoints: vec![],
            review: None,
            collab: None,
            worktree: session_worktree,
            browser: None,
            acp_agent_id: None,
            acp_agent_name: None,
            ai_dispatched: false,
            user_taken_over: false,
            active_schedule_count: 0,
            schedule_count: Some(0),
        };

        self.store.save_session_with_events(&info, &offline_evs, orig_ts)?;

        let rt = Arc::new(new_rt(info.clone()));
        self.sessions.lock().unwrap().insert(info.id.clone(), rt.clone());

        if !launch {
            self.broadcast_updated(&info);
            return Ok((info.id, false));
        }

        let replay = self.needs_history_replay(&info);
        let started = self
            .spec_for(&info, replay, 120, 32)
            .and_then(|spec| self.launch(&rt, spec));
        if let Err(e) = started {
            rt.deleted.store(true, Ordering::Release);
            self.memories.remove_session(&info.id);
            self.session_mcp.remove_session(&info.id);
            self.review_mcp.remove_session(&info.id);
            self.console_mcp.remove_session(&info.id);
            self.bot_mcp.remove_session(&info.id);
            self.sessions.lock().unwrap().remove(&info.id);
            {
                let _persist = rt.persist_lock.lock().unwrap();
                let _ = self.store.delete_session(&info.id);
            }
            return Err(e);
        }
        {
            let _persist = rt.persist_lock.lock().unwrap();
            if !rt.deleted.load(Ordering::Acquire) {
                self.broadcast_updated(&rt.info.lock().unwrap());
            }
        }
        Ok((info.id, false))
    }
}
