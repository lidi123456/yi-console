use super::terminal::norm_cwd;
use super::*;

/// Options for [`Hub::rename_session_worktree`].
#[derive(Debug, Default, Clone)]
pub struct RenameWorktreeOpts<'a> {
    pub branch: &'a str,
    /// Optional guard: only rename the branch if the managed worktree is still on this exact branch name.
    pub expected_branch: Option<&'a str>,
    /// Optional guard: only rename the branch if it is still a temporary placeholder branch.
    pub only_if_temporary: bool,
    /// Automatically append `-2`..`-100` on branch collision (enabled for auto-naming / `only_if_temporary`).
    pub resolve_collision: bool,
    pub from_ai: bool,
}

/// Options for legacy [`Hub::rename_session_meta`] (`yi_session` compatibility).
#[derive(Debug, Default, Clone)]
pub struct RenameSessionMetaOpts<'a> {
    pub title: Option<&'a str>,
    pub only_if_auto_title: bool,
    pub branch_slug: Option<&'a str>,
    pub exact_branch: Option<&'a str>,
    /// Optional guard: only rename the branch if the managed worktree is still on this exact branch name.
    pub expected_branch: Option<&'a str>,
    /// Optional guard: only rename the branch if it is still a placeholder/temporary branch.
    pub only_if_temporary: bool,
    pub from_ai: bool,
}

/// Result of [`Hub::schedule_or_enter_worktree`]: either migrated immediately (when idle) or scheduled for TurnEnd.
#[derive(Debug, Clone)]
pub enum EnterWorktreeOutcome {
    Immediate(SessionInfo),
    Scheduled,
}

impl Hub {
    /// Enter a managed worktree immediately when idle, or defer migration until TurnEnd once background tasks settle.
    /// Used by `yi_console` MCP `worktree.enter` because AI tool calls execute inside an active `Running` turn.
    pub fn schedule_or_enter_worktree(
        self: &Arc<Self>,
        id: &str,
        name: Option<&str>,
        branch: Option<&str>,
        base: Option<&str>,
    ) -> Result<EnterWorktreeOutcome> {
        let rt = self.get(id)?;
        let cwd = rt.info.lock().unwrap().cwd.clone();
        if crate::gitops::repo_root(&crate::paths::expand(&cwd)).is_none() {
            return Err(AppError::i18n("git.notRepo", "Not a Git repository").into());
        }
        let should_defer = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if rt.clearing.load(Ordering::Acquire) {
                return Err(AppError::busy("session.clearing", "Session is clearing, please wait").into());
            }
            if rt.transitioning.load(Ordering::Acquire) {
                return Err(AppError::busy("session.switchingMode", "Session is switching mode, please wait").into());
            }
            if rt.worktree_busy.load(Ordering::Acquire) {
                return Err(AppError::busy("worktree.inProgress", "Worktree switch in progress, please wait").into());
            }
            let cur = rt.info.lock().unwrap().clone();
            if cur.parent_id.is_some()
                || cur.side_chat
                || cur.review.is_some()
                || cur.mode != SessionMode::Structured
                || !cur.tool.has_process()
                || cur.tool == ToolKind::Shell
            {
                return Err(AppError::unsupported(
                    "worktree.topLevelChatOnly",
                    "Only top-level AI chat sessions can enter an isolated worktree",
                )
                .into());
            }
            if cur.worktree.is_some() {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "worktree.alreadyInWorktree",
                    "Session is already in an isolated worktree",
                )
                .into());
            }
            let busy = matches!(cur.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || !cur.background_tasks.is_empty()
                || rt.watch_active.load(Ordering::Relaxed);
            if busy {
                rt.turn.lock().unwrap().pending_enter_worktree = Some(PendingEnterWorktree {
                    name: name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                    branch: branch.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                    base: base.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                });
                true
            } else {
                false
            }
        };
        if should_defer {
            Ok(EnterWorktreeOutcome::Scheduled)
        } else {
            self.enter_worktree(id, name, branch, base)
                .map(EnterWorktreeOutcome::Immediate)
        }
    }

    /// Migrate a main-directory session in-place into a new managed Git worktree, carrying over recent conversation context
    pub fn enter_worktree(
        self: &Arc<Self>,
        id: &str,
        name: Option<&str>,
        branch: Option<&str>,
        base: Option<&str>,
    ) -> Result<SessionInfo> {
        let rt = self.get(id)?;
        let (cur, wt_root, folder_name, auto_branch, wt_temp, auto_rename_seed, mut busy_guard) = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            if rt.clearing.load(Ordering::Acquire) {
                return Err(AppError::busy("session.clearing", "Session is clearing, please wait").into());
            }
            if rt.transitioning.load(Ordering::Acquire) {
                return Err(AppError::busy("session.switchingMode", "Session is switching mode, please wait").into());
            }
            if rt
                .worktree_busy
                .compare_exchange(
                    false,
                    true,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                return Err(AppError::busy("worktree.inProgress", "Worktree switch in progress, please wait").into());
            }
            let busy_guard = Some(FlagGuard(&rt.worktree_busy));
            let cur = rt.info.lock().unwrap().clone();
            if cur.parent_id.is_some() || cur.side_chat || cur.review.is_some() || cur.mode != SessionMode::Structured || !cur.tool.has_process() || cur.tool == ToolKind::Shell {
                return Err(AppError::unsupported(
                    "worktree.topLevelChatOnly",
                    "Only top-level AI chat sessions can enter an isolated worktree",
                )
                .into());
            }
            if cur.worktree.is_some() {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "worktree.alreadyInWorktree",
                    "Session is already in an isolated worktree",
                )
                .into());
            }
            if matches!(cur.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || !cur.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(AppError::busy(
                    "worktree.waitTurnEnd",
                    "Session is still replying; wait for the current turn to finish before entering a worktree",
                )
                .into());
            }

            let settings = self.settings.read().unwrap().clone();
            let wt_root = crate::gitops::worktree_root(&settings);
            let codename_style = crate::gitops::effective_worktree_codename_style(&settings);
            let explicit_name = name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let explicit_branch = branch.map(str::trim).filter(|s| !s.is_empty());
            let naming_mode = crate::gitops::effective_worktree_naming_mode(&settings);
            let first_msg = if explicit_name.is_none() && explicit_branch.is_none() && naming_mode == WorktreeNamingMode::BackgroundCli {
                self.store
                    .events_tail(id, None, 20)
                    .ok()
                    .and_then(|(evs, _)| {
                        evs.into_iter().find_map(|e| match e.body {
                            EventBody::UserMessage { text, .. } => {
                                let clean = strip_handoff_prefix(&text).trim().to_string();
                                (!clean.is_empty() && !super::deliver::is_control_slash_text(&clean)).then_some(clean)
                            }
                            _ => None,
                        })
                    })
            } else {
                None
            };
            let auto_rename_seed = if explicit_name.is_some() || explicit_branch.is_some() {
                None
            } else {
                let title_seed = Some(cur.title.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !(cur.title_auto && super::deliver::is_control_slash_text(s)));
                title_seed.or(first_msg.as_deref()).map(str::to_string)
            };
            let folder_name = explicit_name.clone().unwrap_or_else(|| {
                explicit_branch
                    .and_then(|b| crate::gitops::sanitize_worktree_folder_name(&wt_root, &cur.cwd, b))
                    .unwrap_or_else(|| {
                        crate::gitops::pick_worktree_codename(&wt_root, &cur.cwd, id, codename_style)
                    })
            });
            let (auto_branch, wt_temp) = if explicit_name.is_some() {
                (None, false)
            } else {
                plan_session_worktree_naming(&settings, explicit_branch, auto_rename_seed.as_deref())
            };
            (cur, wt_root, folder_name, auto_branch, wt_temp, auto_rename_seed, busy_guard)
        };

        let (wt_path, wt_meta) = crate::gitops::worktree_add_session(
            &wt_root,
            &cur.cwd,
            &folder_name,
            branch,
            auto_branch.as_deref(),
            base,
            wt_temp,
        )?;

        let base_label = wt_meta.base_branch.as_deref().unwrap_or("HEAD").to_string();
        let updated = {
            let _delivery = rt.delivery_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                crate::gitops::worktree_remove_best_effort(&wt_root, &wt_path, true, true);
                drop(busy_guard.take());
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let retired = self.retire_idle_process(id, &rt, cur.mode);
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                crate::gitops::worktree_remove_best_effort(&wt_root, &wt_path, true, true);
                drop(busy_guard.take());
                return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
            }
            let (prev_info, updated) = {
                let mut i = rt.info.lock().unwrap();
                let prev = i.clone();
                i.cwd = wt_path.clone();
                i.worktree = Some(wt_meta.clone());
                i.external_id = None;
                i.synced_users = None;
                if retired && matches!(i.status, SessionStatus::Idle | SessionStatus::Starting) {
                    i.status = SessionStatus::Exited;
                }
                (prev, i.clone())
            };
            if let Err(e) = self.store.save_session(&updated) {
                *rt.info.lock().unwrap() = prev_info;
                crate::gitops::worktree_remove_best_effort(&wt_root, &wt_path, true, true);
                drop(busy_guard.take());
                return Err(e);
            }
            self.bump_worktree_sync_gen();
            let has_history = cur.external_id.is_some() || self.store.count_user_messages(id).unwrap_or(0) > 0;
            // Compute handoff digest BEFORE acquiring leaf lock `rt.turn` so `store.conn` is never acquired under `rt.turn`.
            let handoff = if has_history {
                let note = format!(
                    "This session moved in place from the main repository ({}) into an isolated Git worktree at {wt_path} on branch {} (based on {base_label}). Perform all further edits and commands inside this worktree directory.",
                    wt_meta.repo_root, wt_meta.branch
                );
                self.workspace_handoff_digest(id, &note)
            } else {
                None
            };
            {
                let mut turn = rt.turn.lock().unwrap();
                turn.pending_enter_worktree = None;
                if handoff.is_some() {
                    turn.pending_handoff = handoff;
                }
            }
            {
                let mut proc = rt.proc.lock().unwrap();
                proc.restart_pending = false;
                proc.clear_commands();
            }
            if wt_meta.temporary_branch {
                rt.branch_naming_hint_sent.store(false, Ordering::Release);
            }
            crate::statusline::invalidate_session(id);
            self.broadcast_updated(&updated);
            drop(busy_guard.take());
            updated
        };
        self.emit(
            id,
            0,
            EventBody::system_coded(
                ErrorDetail::new("worktree.entered")
                    .param("branch", wt_meta.branch.clone())
                    .param("base", base_label.clone()),
                format!("Moved into isolated worktree: {} (based on {})", wt_meta.branch, base_label),
            ),
        );
        if wt_meta.temporary_branch {
            let settings = self.settings.read().unwrap().clone();
            if crate::gitops::effective_worktree_naming_mode(&settings) == WorktreeNamingMode::BackgroundCli {
                if let Some(seed) = auto_rename_seed.as_deref() {
                    self.maybe_auto_rename_worktree(id, seed);
                }
            }
        }
        Ok(updated)
    }

    /// Current worktree branch-sync generation (incremented on every explicit branch mutation)
    pub fn worktree_sync_gen(&self) -> u64 {
        self.worktree_sync_gen.load(Ordering::Acquire)
    }

    /// Increment the worktree branch-sync generation to invalidate in-flight passive branch snapshots
    pub fn bump_worktree_sync_gen(&self) -> u64 {
        self.worktree_sync_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Rename the Git branch bound to this session's worktree (`git branch -m`), keeping its directory intact
    pub fn rename_worktree_branch(self: &Arc<Self>, id: &str, new_branch: &str) -> Result<SessionInfo> {
        let rt = self.get(id)?;
        let cur = rt.info.lock().unwrap().clone();
        if cur.worktree.is_none() {
            return Err(AppError::i18n("worktree.notBound", "Session is not bound to an isolated worktree").into());
        }
        self.bump_worktree_sync_gen();
        let res = crate::gitops::rename_branch(&cur.cwd, None, new_branch, false)?;
        self.bump_worktree_sync_gen();
        let old_branch = res["oldBranch"].as_str().unwrap_or("");
        let final_branch = res["branch"].as_str().unwrap_or(new_branch);
        let changed = res["changed"].as_bool().unwrap_or(false);
        self.sync_worktree_branch_for_cwd(&cur.cwd, final_branch);
        if let Some(info) = self.persist_info_best_effort(&rt, |i| {
            if let Some(wt) = i.worktree.as_mut() {
                if wt.branch != final_branch || wt.temporary_branch {
                    wt.branch = final_branch.to_string();
                    wt.temporary_branch = false;
                    return true;
                }
            }
            false
        }) {
            crate::statusline::invalidate_session(&info.id);
        }
        rt.branch_naming_hint_sent.store(true, Ordering::Release);
        if changed {
            self.emit(
                id,
                0,
                EventBody::system_coded(
                    ErrorDetail::new("worktree.branchRenamed")
                        .param("from", old_branch)
                        .param("to", final_branch),
                    format!("Worktree branch renamed: {old_branch} -> {final_branch}"),
                ),
            );
        }
        self.info(id)
    }

    /// Update a session's title (called by `yi_console` `session.rename` action; works in any directory)
    pub fn rename_session_title(
        self: &Arc<Self>,
        id: &str,
        title: &str,
        only_if_auto: bool,
        from_ai: bool,
    ) -> Result<Value> {
        let rt = self.get(id)?;
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let cur = rt.info.lock().unwrap().clone();
        if cur.review.is_some() {
            return Err(AppError::forbidden(
                "session.reviewNoRenameTitle",
                "Read-only review sessions cannot be renamed via MCP",
            )
            .into());
        }
        let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
        let clean_title = truncate(collapsed.trim(), 80);
        if clean_title.is_empty() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.titleRequired",
                "Provide a non-empty session title",
            )
            .into());
        }
        let mut title_changed = false;
        let mut skipped_title: Option<String> = None;
        let mut unchanged_title: Option<String> = None;
        let updated = self.persist_info(&rt, |i| {
            if only_if_auto && !rt.title_auto.load(Ordering::Acquire) && !i.title.trim().is_empty() {
                skipped_title = Some(i.title.clone());
                if from_ai {
                    rt.title_naming_hint_sent.store(true, Ordering::Release);
                }
                return false;
            }
            let was_auto = i.title_auto;
            i.title_auto = false;
            rt.title_auto.store(false, Ordering::Release);
            if from_ai {
                rt.title_naming_hint_sent.store(true, Ordering::Release);
            }
            if i.title != clean_title {
                i.title = clean_title.clone();
                title_changed = true;
                true
            } else {
                unchanged_title = Some(i.title.clone());
                was_auto
            }
        })?;
        if let Some(existing) = skipped_title {
            return Ok(json!({
                "title": existing,
                "titleChanged": false,
                "titleSkippedReason": "Session title was already finalized or set manually; skipped auto-rename",
            }));
        }
        let final_title = updated
            .map(|u| u.title)
            .or(unchanged_title)
            .unwrap_or(clean_title);
        Ok(json!({
            "title": final_title,
            "titleChanged": title_changed,
            "titleSkippedReason": Value::Null,
        }))
    }

    /// Rename the current session's managed Git worktree branch (called by `yi_console` `worktree.rename` action)
    pub fn rename_session_worktree(
        self: &Arc<Self>,
        id: &str,
        opts: RenameWorktreeOpts<'_>,
    ) -> Result<Value> {
        let rt = self.get(id)?;
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let cur = rt.info.lock().unwrap().clone();
        let raw_branch = opts.branch.trim();
        if raw_branch.is_empty() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "worktree.invalidBranchName",
                "Invalid branch name: provide a valid Git branch name (e.g. feat/add-oauth, fix/login-timeout)",
            )
            .into());
        }
        let desired = if opts.only_if_temporary || opts.resolve_collision {
            crate::gitops::parse_generated_branch_name(raw_branch).ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "worktree.invalidBranchName",
                    "Invalid branch name: provide a valid Git branch name (e.g. feat/add-oauth, fix/login-timeout)",
                )
            })?
        } else {
            let trimmed = raw_branch
                .trim_matches(|c: char| "`'\"".contains(c))
                .trim();
            if trimmed.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "worktree.invalidBranchName",
                    "Invalid branch name: provide a valid Git branch name (e.g. feat/add-oauth, fix/login-timeout)",
                )
                .into());
            }
            trimmed.to_string()
        };
        let clean_expected_branch = opts.expected_branch.map(str::trim).filter(|s| !s.is_empty());
        let is_guarded = opts.only_if_temporary || clean_expected_branch.is_some();

        let (skip_err, hard_error): (Option<AppError>, bool) = if cur.review.is_some() || cur.side_chat {
            (
                Some(AppError::forbidden(
                    "worktree.sideChatNoRenameBranch",
                    "Side chat and review sessions cannot modify Git branches",
                )),
                true,
            )
        } else if cur.worktree.is_none() {
            (
                Some(AppError::i18n(
                    "worktree.mainDirNoRenameBranch",
                    "Session is running in the main directory rather than an isolated worktree; Git branch was not modified",
                )),
                true,
            )
        } else if let Some(wt) = cur.worktree.as_ref() {
            if wt.attached {
                (
                    Some(AppError::unsupported(
                        "worktree.attachedNoAutoRename",
                        "Session is attached to an existing external worktree; its branch will not be auto-renamed",
                    )),
                    true,
                )
            } else if opts.only_if_temporary && !wt.temporary_branch {
                (
                    Some(AppError::i18n(
                        "worktree.alreadyNamed",
                        "Current worktree branch is already named or not temporary; skipped auto-rename",
                    )),
                    false,
                )
            } else if let Some(exp) = clean_expected_branch.filter(|e| *e != wt.branch.as_str()) {
                (
                    Some(
                        AppError::coded(
                            error_codes::CONFLICT,
                            "worktree.branchMismatchExpected",
                            format!("Current worktree branch changed to {} (expected {exp}); skipped rename", wt.branch),
                        )
                        .param("actual", wt.branch.clone())
                        .param("expected", exp),
                    ),
                    false,
                )
            } else {
                let live_branch = crate::gitops::current_branch(Path::new(&cur.cwd));
                if live_branch.is_none() {
                    (
                        Some(AppError::i18n(
                            "worktree.detachedHead",
                            "Current worktree is in detached HEAD state; Git branch was not modified",
                        )),
                        !is_guarded,
                    )
                } else if live_branch.as_deref() != Some(wt.branch.as_str()) {
                    let actual = live_branch.as_deref().unwrap_or("");
                    (
                        Some(
                            AppError::coded(
                                error_codes::CONFLICT,
                                "worktree.branchDiverged",
                                format!(
                                    "Current worktree is on branch {actual}, which differs from managed branch {}; Git branch was not modified",
                                    wt.branch
                                ),
                            )
                            .param("actual", actual)
                            .param("managed", wt.branch.clone()),
                        ),
                        !is_guarded,
                    )
                } else if opts.from_ai && crate::gitops::has_upstream(Path::new(&cur.cwd)) {
                    (
                        Some(AppError::forbidden(
                            "worktree.pushedToUpstream",
                            "Current worktree branch has an upstream remote branch; rename it manually",
                        )),
                        true,
                    )
                } else {
                    (None, false)
                }
            }
        } else {
            (None, false)
        };

        if let Some(err) = skip_err {
            if hard_error {
                return Err(err.into());
            }
            if opts.from_ai {
                rt.branch_naming_hint_sent.store(true, Ordering::Release);
            }
            return Ok(json!({
                "branch": cur.worktree.as_ref().map(|w| w.branch.clone()),
                "oldBranch": Value::Null,
                "branchChanged": false,
                "branchSkippedReason": err.message,
            }));
        }

        let wt = cur.worktree.as_ref().unwrap();
        self.bump_worktree_sync_gen();
        let res = crate::gitops::rename_branch(&cur.cwd, Some(&wt.branch), &desired, opts.resolve_collision)?;
        self.bump_worktree_sync_gen();
        let prev = res["oldBranch"].as_str().unwrap_or("").to_string();
        let next = res["branch"].as_str().unwrap_or(&desired).to_string();
        let changed = res["changed"].as_bool().unwrap_or(false);

        let mut wt_updated = false;
        let updated = self.persist_info(&rt, |i| {
            if let Some(wt) = i.worktree.as_mut() {
                if wt.branch != next || wt.temporary_branch {
                    wt.branch = next.clone();
                    wt.temporary_branch = false;
                    wt_updated = true;
                    return true;
                }
            }
            false
        })?;
        if let Some(updated) = updated {
            if wt_updated {
                crate::statusline::invalidate_session(&updated.id);
            }
        }
        self.sync_worktree_branch_for_cwd(&cur.cwd, &next);
        if changed {
            self.emit(
                id,
                0,
                EventBody::system_coded(
                    ErrorDetail::new("worktree.branchRenamed")
                        .param("from", prev.clone())
                        .param("to", next.clone()),
                    format!("Worktree branch renamed: {prev} -> {next}"),
                ),
            );
        }
        if opts.from_ai {
            rt.branch_naming_hint_sent.store(true, Ordering::Release);
        }

        Ok(json!({
            "branch": next,
            "oldBranch": prev,
            "branchChanged": changed,
            "branchSkippedReason": Value::Null,
        }))
    }

    /// Update a session's title and/or its managed Git worktree branch (legacy `yi_session` compatibility)
    pub fn rename_session_meta(
        self: &Arc<Self>,
        id: &str,
        opts: RenameSessionMetaOpts<'_>,
    ) -> Result<Value> {
        let rt = self.get(id)?;
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let clean_title = opts.title.map(str::trim).filter(|s| !s.is_empty());
        let clean_slug = opts.branch_slug.map(str::trim).filter(|s| !s.is_empty());
        let clean_branch = opts.exact_branch.map(str::trim).filter(|s| !s.is_empty());
        if clean_title.is_none() && clean_slug.is_none() && clean_branch.is_none() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "worktree.renameMissingArgs",
                "Provide at least one of title, branchSlug, or branch",
            )
            .into());
        }
        let cur = rt.info.lock().unwrap().clone();
        let mut final_branch: Option<String> = cur.worktree.as_ref().map(|w| w.branch.clone());
        let mut old_branch: Option<String> = None;
        let mut branch_changed = false;
        let mut branch_skipped_reason: Option<String> = None;

        // Validate and execute any Git branch rename BEFORE persisting the title so a failed branch rename
        // never leaves a half-committed title change while reporting a tool error.
        if let Some((raw_br, resolve_collision)) = clean_branch
            .map(|b| (b, false))
            .or_else(|| clean_slug.map(|s| (s, true)))
        {
            match self.rename_session_worktree(
                id,
                RenameWorktreeOpts {
                    branch: raw_br,
                    expected_branch: opts.expected_branch,
                    only_if_temporary: opts.only_if_temporary,
                    resolve_collision,
                    from_ai: opts.from_ai,
                },
            ) {
                Ok(res) => {
                    final_branch = res["branch"].as_str().map(str::to_string);
                    old_branch = res["oldBranch"].as_str().map(str::to_string);
                    branch_changed = res["branchChanged"].as_bool().unwrap_or(false);
                    branch_skipped_reason = res["branchSkippedReason"].as_str().map(str::to_string);
                }
                Err(e) => {
                    if clean_title.is_none() {
                        return Err(e);
                    }
                    let soft_skip = e
                        .chain()
                        .find_map(|c| c.downcast_ref::<AppError>())
                        .and_then(|a| a.detail.as_ref())
                        .is_some_and(|d| {
                            matches!(
                                d.key.as_str(),
                                "worktree.mainDirNoRenameBranch"
                                    | "worktree.attachedNoAutoRename"
                                    | "worktree.branchDiverged"
                                    | "worktree.detachedHead"
                                    | "worktree.sideChatNoRenameBranch"
                                    | "worktree.pushedToUpstream"
                            )
                        });
                    if !soft_skip {
                        return Err(e);
                    }
                    branch_skipped_reason = Some(e.to_string());
                }
            }
        }

        let (final_title, title_changed, title_skipped_reason) = if let Some(t) = clean_title {
            let res = self.rename_session_title(id, t, opts.only_if_auto_title, opts.from_ai)?;
            (
                res["title"].as_str().unwrap_or("").to_string(),
                res["titleChanged"].as_bool().unwrap_or(false),
                res["titleSkippedReason"].as_str().map(str::to_string),
            )
        } else {
            (cur.title, false, None)
        };

        Ok(json!({
            "title": final_title,
            "titleChanged": title_changed,
            "titleSkippedReason": title_skipped_reason,
            "branch": final_branch,
            "oldBranch": old_branch,
            "branchChanged": branch_changed,
            "branchSkippedReason": branch_skipped_reason,
        }))
    }

    /// Authoritatively reconcile `SessionInfo.worktree.branch` for every session bound to `cwd`
    pub fn sync_worktree_branch_for_cwd(&self, cwd: &str, live_branch: &str) {
        self.bump_worktree_sync_gen();
        self.sync_worktree_branch_for_cwd_inner(cwd, live_branch, None);
    }

    /// Passively reconcile `SessionInfo.worktree.branch` for `cwd` only if `expected_gen` still matches and on-disk HEAD confirms drift
    pub fn sync_worktree_branch_for_cwd_if_fresh(&self, cwd: &str, live_branch: &str, expected_gen: u64) {
        self.sync_worktree_branch_for_cwd_inner(cwd, live_branch, Some(expected_gen));
    }

    fn reconcile_session_branch(
        &self,
        rt: &SessionRt,
        sess_cwd: &str,
        cur_branch: &str,
        proposed_branch: &str,
        expected_gen: Option<u64>,
        cwd_keys: Option<(&str, &str)>,
    ) -> bool {
        let verified_branch = if let Some(g) = expected_gen {
            let Some(actual) = crate::gitops::current_branch(Path::new(sess_cwd)) else {
                return true;
            };
            let Some(trimmed) = valid_synced_branch_name(&actual) else {
                return true;
            };
            if trimmed == cur_branch {
                return true;
            }
            if self.worktree_sync_gen() != g {
                return false;
            }
            trimmed.to_string()
        } else {
            proposed_branch.to_string()
        };
        if let Some(info) = self.persist_info_best_effort(rt, |i| {
            if expected_gen.is_some_and(|g| self.worktree_sync_gen() != g) {
                return false;
            }
            let cwd_ok = cwd_keys.is_none_or(|(raw_key, canon_key)| {
                norm_cwd(&i.cwd) == raw_key || canonical_cwd_key(&i.cwd) == canon_key
            });
            if cwd_ok && i.worktree.as_ref().is_some_and(|w| w.branch != verified_branch) {
                if let Some(wt) = i.worktree.as_mut() {
                    wt.branch = verified_branch;
                    wt.temporary_branch = false;
                    return true;
                }
            }
            false
        }) {
            crate::statusline::invalidate_session(&info.id);
        }
        true
    }

    fn sync_worktree_branch_for_cwd_inner(&self, cwd: &str, live_branch: &str, expected_gen: Option<u64>) {
        if expected_gen.is_some_and(|g| self.worktree_sync_gen() != g) {
            return;
        }
        let Some(branch) = valid_synced_branch_name(live_branch) else {
            return;
        };
        let raw_key = norm_cwd(cwd);
        let canon_key = canonical_cwd_key(cwd);
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            if expected_gen.is_some_and(|g| self.worktree_sync_gen() != g) {
                return;
            }
            let candidate = {
                let i = rt.info.lock().unwrap();
                i.worktree.as_ref().map(|w| (i.cwd.clone(), w.branch.clone()))
            };
            let Some((sess_cwd, cur_branch)) = candidate else {
                continue;
            };
            if cur_branch == branch {
                continue;
            }
            if norm_cwd(&sess_cwd) != raw_key && canonical_cwd_key(&sess_cwd) != canon_key {
                continue;
            }
            if !self.reconcile_session_branch(
                &rt,
                &sess_cwd,
                &cur_branch,
                branch,
                expected_gen,
                Some((&raw_key, &canon_key)),
            ) {
                return;
            }
        }
    }

    /// Authoritatively batch-reconcile `SessionInfo.worktree.branch` for `(cwd, live_branch)` pairs in O(W + S_wt)
    pub fn sync_worktree_branches_batch(&self, pairs: &[(String, String)]) {
        self.bump_worktree_sync_gen();
        self.sync_worktree_branches_batch_inner(pairs, None);
    }

    /// Passively batch-reconcile `SessionInfo.worktree.branch` only while `expected_gen` matches and on-disk HEAD confirms drift
    pub fn sync_worktree_branches_batch_if_fresh(&self, pairs: &[(String, String)], expected_gen: u64) {
        self.sync_worktree_branches_batch_inner(pairs, Some(expected_gen));
    }

    fn sync_worktree_branches_batch_inner(&self, pairs: &[(String, String)], expected_gen: Option<u64>) {
        if expected_gen.is_some_and(|g| self.worktree_sync_gen() != g) {
            return;
        }
        let valid: Vec<(&str, &str)> = pairs
            .iter()
            .filter_map(|(cwd, branch)| valid_synced_branch_name(branch).map(|b| (cwd.as_str(), b)))
            .collect();
        if valid.is_empty() {
            return;
        }
        let mut by_raw: std::collections::HashMap<String, &str> = std::collections::HashMap::with_capacity(valid.len());
        let mut by_canon: std::collections::HashMap<String, &str> = std::collections::HashMap::with_capacity(valid.len());
        for &(cwd, branch) in &valid {
            by_raw.entry(norm_cwd(cwd)).or_insert(branch);
        }
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let mut canon_built = false;
        for rt in list {
            if expected_gen.is_some_and(|g| self.worktree_sync_gen() != g) {
                return;
            }
            let candidate = {
                let i = rt.info.lock().unwrap();
                i.worktree.as_ref().map(|w| (i.cwd.clone(), w.branch.clone()))
            };
            let Some((sess_cwd, cur_branch)) = candidate else {
                continue;
            };
            let raw_key = norm_cwd(&sess_cwd);
            let live_opt = by_raw.get(&raw_key).copied().or_else(|| {
                if !canon_built {
                    for &(cwd, branch) in &valid {
                        by_canon.entry(canonical_cwd_key(cwd)).or_insert(branch);
                    }
                    canon_built = true;
                }
                by_canon.get(&canonical_cwd_key(&sess_cwd)).copied()
            });
            let Some(live_branch) = live_opt else {
                continue;
            };
            if cur_branch == live_branch {
                continue;
            }
            if !self.reconcile_session_branch(&rt, &sess_cwd, &cur_branch, live_branch, expected_gen, None) {
                return;
            }
        }
    }

    /// Background batch reconciliation for `git.worktrees` responses so RPC returns without waiting on session locks or disk canonicalization
    pub(crate) fn sync_worktree_branches_async(self: &Arc<Self>, pairs: Vec<(String, String)>, expected_gen: u64) {
        if pairs.is_empty() || self.worktree_sync_gen() != expected_gen {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let hub = self.clone();
            handle.spawn_blocking(move || hub.sync_worktree_branches_batch_if_fresh(&pairs, expected_gen));
        } else {
            self.sync_worktree_branches_batch_if_fresh(&pairs, expected_gen);
        }
    }

    /// Background check of current git branch for a worktree session after an agent turn finishes
    pub(crate) fn sync_worktree_branch_async(self: &Arc<Self>, id: &str) {
        let Ok(info) = self.info(id) else {
            return;
        };
        if info.worktree.is_none() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let hub = self.clone();
        let cwd = info.cwd;
        let start_gen = self.worktree_sync_gen();
        handle.spawn(async move {
            let cwd_bg = cwd.clone();
            if let Ok(Some(branch)) =
                tokio::task::spawn_blocking(move || crate::gitops::current_branch(Path::new(&cwd_bg))).await
            {
                hub.sync_worktree_branch_for_cwd_if_fresh(&cwd, &branch, start_gen);
            }
        });
    }

    /// Apply a resolved semantic branch name to a temporary session worktree branch unless manually renamed or pushed already
    pub fn apply_auto_worktree_branch(&self, id: &str, branch: &str) -> Result<bool> {
        let rt = self.get(id)?;
        let cur = rt.info.lock().unwrap().clone();
        let Some(wt) = cur.worktree else {
            return Ok(false);
        };
        if !wt.temporary_branch {
            return Ok(false);
        }
        let work_dir = Path::new(&cur.cwd);
        if crate::gitops::current_branch(work_dir).as_deref() != Some(wt.branch.as_str()) {
            return Ok(false);
        }
        if crate::gitops::has_upstream(work_dir) {
            return Ok(false);
        }
        let Some(desired) = crate::gitops::parse_generated_branch_name(branch) else {
            return Ok(false);
        };
        self.bump_worktree_sync_gen();
        let res = crate::gitops::rename_branch(&cur.cwd, Some(&wt.branch), &desired, true)?;
        self.bump_worktree_sync_gen();
        let final_branch = res["branch"].as_str().unwrap_or(&desired);
        self.sync_worktree_branch_for_cwd(&cur.cwd, final_branch);
        Ok(res["changed"].as_bool().unwrap_or(false))
    }

    /// Automatically rename a temporary session worktree branch into a semantic English branch in the background
    pub(crate) fn maybe_auto_rename_worktree(self: &Arc<Self>, id: &str, source_text: &str) {
        let settings = self.settings.read().unwrap().clone();
        if crate::gitops::effective_worktree_naming_mode(&settings) != WorktreeNamingMode::BackgroundCli {
            return;
        }
        let source = strip_handoff_prefix(source_text).trim().to_string();
        if source.is_empty() {
            return;
        }
        let Ok(rt) = self.get(id) else {
            return;
        };
        let (tool, account_id, temp) = {
            let i = rt.info.lock().unwrap();
            (
                i.tool,
                i.account_id.clone(),
                i.worktree.as_ref().is_some_and(|w| w.temporary_branch),
            )
        };
        if !temp {
            return;
        }
        if rt
            .worktree_auto_renaming
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            rt.worktree_auto_renaming.store(false, std::sync::atomic::Ordering::Release);
            return;
        };
        let hub = self.clone();
        let sid = id.to_string();
        let has_custom_prompt = crate::gitops::has_custom_worktree_naming_prompt(&settings);
        handle.spawn(async move {
            let _busy_guard = FlagGuard(&rt.worktree_auto_renaming);
            let branch = if has_custom_prompt {
                generate_branch_name_via_cli(&hub, tool, account_id.as_deref(), &source).await
            } else {
                let det = crate::gitops::derive_semantic_branch(&source);
                if let Some(ref b) = det {
                    if crate::gitops::is_strong_ascii_branch(&source, b) {
                        Some(b.clone())
                    } else {
                        generate_branch_name_via_cli(&hub, tool, account_id.as_deref(), &source).await
                    }
                } else {
                    generate_branch_name_via_cli(&hub, tool, account_id.as_deref(), &source).await
                }
            };
            if let Some(branch) = branch {
                let hub2 = hub.clone();
                let sid2 = sid.clone();
                let _ = tokio::task::spawn_blocking(move || hub2.apply_auto_worktree_branch(&sid2, &branch)).await;
            }
        });
    }
}

fn valid_synced_branch_name(s: &str) -> Option<&str> {
    let b = s.trim();
    if b.is_empty() || b == "HEAD" || b == "HEAD (detached)" {
        None
    } else {
        Some(b)
    }
}

/// Choose worktree branch planning: `(auto_branch, temporary_branch)`
pub(super) fn plan_session_worktree_naming(
    settings: &DaemonSettings,
    explicit_branch: Option<&str>,
    seed_text: Option<&str>,
) -> (Option<String>, bool) {
    if explicit_branch.map(str::trim).is_some_and(|s| !s.is_empty()) {
        return (None, false);
    }
    match crate::gitops::effective_worktree_naming_mode(settings) {
        WorktreeNamingMode::Off => (None, false),
        WorktreeNamingMode::Mcp => (
            None,
            crate::gitops::effective_allow_ai_worktree_rename(settings),
        ),
        WorktreeNamingMode::BackgroundCli => {
            if !crate::gitops::has_custom_worktree_naming_prompt(settings) {
                let seed = seed_text.map(str::trim).filter(|s| !s.is_empty());
                let semantic = seed.and_then(crate::gitops::derive_semantic_branch);
                if let (Some(src), Some(br)) = (seed, semantic.as_deref()) {
                    if crate::gitops::is_strong_ascii_branch(src, br) {
                        return (Some(br.to_string()), false);
                    }
                }
            }
            (None, true)
        }
    }
}

fn canonical_cwd_key(cwd: &str) -> String {
    let expanded = crate::paths::expand(cwd);
    let canon = expanded.canonicalize().unwrap_or(expanded);
    norm_cwd(&canon.to_string_lossy())
}

/// Resolve the sole CLI target allowed for background branch naming: strictly the session's own tool
/// (Claude or Codex only) and its own bound account. Returns `None` for other tools or when an explicit
/// `account_id` cannot be resolved, so prompts are never sent to a different tool or account.
pub(super) fn resolve_branch_slug_cli_target(
    hub: &Hub,
    session_tool: ToolKind,
    account_id: Option<&str>,
) -> Option<(ToolKind, Option<crate::accounts::ResolvedAccount>)> {
    if !matches!(session_tool, ToolKind::Claude | ToolKind::Codex) {
        return None;
    }
    let resolved = hub.accounts.resolve(session_tool, account_id);
    if account_id.is_some() && resolved.is_none() {
        return None;
    }
    Some((session_tool, resolved))
}

#[cfg(test)]
async fn generate_branch_name_via_cli(
    _hub: &Arc<Hub>,
    _session_tool: ToolKind,
    _account_id: Option<&str>,
    _source_text: &str,
) -> Option<String> {
    None
}

#[cfg(not(test))]
async fn generate_branch_name_via_cli(
    hub: &Arc<Hub>,
    session_tool: ToolKind,
    account_id: Option<&str>,
    source_text: &str,
) -> Option<String> {
    use tokio::io::AsyncWriteExt;

    let (kind, resolved) = resolve_branch_slug_cli_target(hub, session_tool, account_id)?;
    let settings = hub.settings.read().unwrap().clone();
    let program = crate::tools::resolve(kind, &settings)?;
    let snippet: String = source_text.chars().take(600).collect();
    let rules = crate::gitops::effective_worktree_naming_prompt(&settings);
    let prompt = format!(
        "Generate a concise Git branch name for this coding task.\n\
         Rules: {rules}\n\
         Output ONLY the single Git branch name and nothing else (no explanation, no code fences).\n\nTask:\n{snippet}"
    );
    let args: Vec<String> = match kind {
        ToolKind::Claude => [
            "-p",
            "--output-format",
            "text",
            "--no-session-persistence",
            "--tools",
            "",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        ToolKind::Codex => [
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--ephemeral",
            "-",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        _ => return None,
    };
    let mut cmd: tokio::process::Command = adapters::std_command(&program, &args).into();
    if let Some(res) = &resolved {
        for k in &res.env_unset {
            cmd.env_remove(k);
        }
        for (k, v) in &res.env {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn().ok()?;
    let prompt_bytes = prompt.as_bytes().to_vec();
    let out = tokio::time::timeout(std::time::Duration::from_secs(15), async move {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&prompt_bytes).await;
        }
        child.wait_with_output().await
    })
    .await;
    if let Ok(Ok(output)) = out {
        if output.status.success() {
            return crate::gitops::parse_generated_branch_name(&String::from_utf8_lossy(&output.stdout));
        }
    }
    None
}
