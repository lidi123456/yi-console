use super::terminal::norm_cwd;
use super::*;

/// Options for [`Hub::rename_session_meta`].
#[derive(Debug, Default, Clone)]
pub struct RenameSessionMetaOpts<'a> {
    pub title: Option<&'a str>,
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
        let (cur, wt_root, folder_name, auto_slug, wt_prefix, wt_temp, auto_rename_seed, mut busy_guard) = {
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
            let wt_prefix = crate::gitops::effective_worktree_branch_prefix(&settings);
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
                                (!clean.is_empty() && !clean.starts_with('/')).then_some(clean)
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
                let title_seed = Some(cur.title.as_str()).map(str::trim).filter(|s| !s.is_empty());
                title_seed.or(first_msg.as_deref()).map(str::to_string)
            };
            let folder_name = explicit_name.clone().unwrap_or_else(|| {
                explicit_branch
                    .and_then(|b| crate::gitops::sanitize_worktree_folder_name(&wt_root, &cur.cwd, b))
                    .unwrap_or_else(|| {
                        crate::gitops::pick_worktree_codename(&wt_root, &cur.cwd, id, codename_style, &wt_prefix)
                    })
            });
            let (auto_slug, wt_prefix, wt_temp) = if let Some(n) = explicit_name {
                (Some(n), wt_prefix, false)
            } else {
                plan_session_worktree_naming(&folder_name, &settings, explicit_branch, auto_rename_seed.as_deref())
            };
            (cur, wt_root, folder_name, auto_slug, wt_prefix, wt_temp, auto_rename_seed, busy_guard)
        };

        let (wt_path, wt_meta) = crate::gitops::worktree_add_session(
            &wt_root,
            &cur.cwd,
            &folder_name,
            branch,
            auto_slug.as_deref(),
            base,
            &wt_prefix,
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
                rt.naming_hint_sent.store(false, Ordering::Release);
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

    /// Update a session's title and/or its managed Git worktree branch (called by `yi_session` `rename` action)
    pub fn rename_session_meta(
        self: &Arc<Self>,
        id: &str,
        opts: RenameSessionMetaOpts<'_>,
    ) -> Result<Value> {
        let rt = self.get(id)?;
        if rt.deleted.load(Ordering::Acquire) {
            return Err(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted").into());
        }
        let cur = rt.info.lock().unwrap().clone();
        let clean_title = opts
            .title
            .map(|raw| {
                let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                truncate(collapsed.trim(), 80)
            })
            .filter(|s| !s.is_empty());
        let clean_slug_raw = opts.branch_slug.map(str::trim).filter(|s| !s.is_empty());
        let clean_branch = opts.exact_branch.map(str::trim).filter(|s| !s.is_empty());
        let clean_expected_branch = opts.expected_branch.map(str::trim).filter(|s| !s.is_empty());
        if clean_title.is_none() && clean_slug_raw.is_none() && clean_branch.is_none() {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "worktree.renameMissingArgs",
                "Provide at least one of title, branchSlug, or branch",
            )
            .into());
        }
        let parsed_slug = if clean_branch.is_none() {
            match clean_slug_raw {
                Some(raw) => Some(crate::gitops::parse_generated_branch_slug(raw).ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "worktree.invalidBranchSlug",
                        "Invalid branchSlug: provide 2 to 5 lowercase English words (kebab-case, without prefix)",
                    )
                })?),
                None => None,
            }
        } else {
            None
        };

        // Validate and execute any Git branch rename BEFORE persisting the title so a failed branch rename
        // never leaves a half-committed title change while reporting a tool error.
        let want_branch = clean_branch.is_some() || parsed_slug.is_some();
        let is_guarded = opts.only_if_temporary || clean_expected_branch.is_some();
        let mut final_branch: Option<String> = cur.worktree.as_ref().map(|w| w.branch.clone());
        let mut old_branch: Option<String> = None;
        let mut branch_changed = false;
        let mut branch_skipped_reason: Option<String> = None;
        let mut renamed_branch: Option<(String, String, bool)> = None;

        if want_branch {
            let (skip_err, hard_error_if_no_title): (Option<AppError>, bool) = if cur.review.is_some() || cur.side_chat {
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
                if hard_error_if_no_title && clean_title.is_none() {
                    return Err(err.into());
                }
                branch_skipped_reason = Some(err.message);
            } else {
                let wt = cur.worktree.as_ref().unwrap();
                let (desired, resolve_collision) = if let Some(exact) = clean_branch {
                    (exact.to_string(), false)
                } else {
                    let slug = parsed_slug.as_deref().unwrap_or("");
                    let prefix = crate::gitops::effective_worktree_branch_prefix(&self.settings.read().unwrap());
                    (crate::gitops::format_worktree_branch(&prefix, slug), true)
                };
                self.bump_worktree_sync_gen();
                let res = crate::gitops::rename_branch(&cur.cwd, Some(&wt.branch), &desired, resolve_collision)?;
                self.bump_worktree_sync_gen();
                let prev = res["oldBranch"].as_str().unwrap_or("").to_string();
                let next = res["branch"].as_str().unwrap_or(&desired).to_string();
                let changed = res["changed"].as_bool().unwrap_or(false);
                renamed_branch = Some((prev, next, changed));
            }
        }

        let mut final_title = cur.title.clone();
        let mut title_changed = false;
        let mut wt_updated = false;
        if clean_title.is_some() || renamed_branch.is_some() {
            let updated = self.persist_info(&rt, |i| {
                let mut dirty = false;
                if let Some(ref next_title) = clean_title {
                    if i.title != *next_title {
                        i.title = next_title.clone();
                        title_changed = true;
                        dirty = true;
                    }
                }
                if let Some((_, ref next_branch, _)) = renamed_branch {
                    if let Some(wt) = i.worktree.as_mut() {
                        if wt.branch != *next_branch || wt.temporary_branch {
                            wt.branch = next_branch.clone();
                            wt.temporary_branch = false;
                            wt_updated = true;
                            dirty = true;
                        }
                    }
                }
                dirty
            })?;
            if let Some(updated) = updated {
                final_title = updated.title;
                if wt_updated {
                    crate::statusline::invalidate_session(&updated.id);
                }
            } else if let Some(next_title) = clean_title {
                final_title = next_title;
            }
        }
        if let Some((prev, next, changed)) = renamed_branch {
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
            old_branch = Some(prev);
            final_branch = Some(next);
            branch_changed = changed;
        }
        if opts.from_ai {
            rt.naming_hint_sent.store(true, Ordering::Release);
        }

        Ok(json!({
            "title": final_title,
            "titleChanged": title_changed,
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

    /// Apply a resolved slug to a temporary session worktree branch unless manually renamed or pushed already
    pub fn apply_auto_worktree_branch_slug(&self, id: &str, slug: &str) -> Result<bool> {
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
        let prefix = crate::gitops::effective_worktree_branch_prefix(&self.settings.read().unwrap());
        let desired = crate::gitops::format_worktree_branch(&prefix, slug);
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
        handle.spawn(async move {
            let _busy_guard = FlagGuard(&rt.worktree_auto_renaming);
            let det = crate::gitops::derive_semantic_slug(&source);
            let slug = if let Some(ref s) = det {
                if crate::gitops::is_strong_ascii_slug(&source, s) {
                    Some(s.clone())
                } else {
                    generate_branch_slug_via_cli(&hub, tool, account_id.as_deref(), &source).await
                }
            } else {
                generate_branch_slug_via_cli(&hub, tool, account_id.as_deref(), &source).await
            };
            if let Some(slug) = slug {
                let hub2 = hub.clone();
                let sid2 = sid.clone();
                let _ = tokio::task::spawn_blocking(move || hub2.apply_auto_worktree_branch_slug(&sid2, &slug)).await;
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

/// Choose worktree branch planning: `(auto_slug, prefix, temporary_branch)`
pub(super) fn plan_session_worktree_naming(
    folder_name: &str,
    settings: &DaemonSettings,
    explicit_branch: Option<&str>,
    seed_text: Option<&str>,
) -> (Option<String>, String, bool) {
    let prefix = crate::gitops::effective_worktree_branch_prefix(settings);
    if explicit_branch.map(str::trim).is_some_and(|s| !s.is_empty()) {
        return (None, prefix, false);
    }
    match crate::gitops::effective_worktree_naming_mode(settings) {
        WorktreeNamingMode::Off => (Some(folder_name.to_string()), prefix, false),
        WorktreeNamingMode::Mcp => (
            Some(folder_name.to_string()),
            prefix,
            crate::gitops::effective_allow_ai_session_rename(settings),
        ),
        WorktreeNamingMode::BackgroundCli => {
            let seed = seed_text.map(str::trim).filter(|s| !s.is_empty());
            let semantic = seed.and_then(crate::gitops::derive_semantic_slug);
            if let (Some(src), Some(sl)) = (seed, semantic.as_deref()) {
                if crate::gitops::is_strong_ascii_slug(src, sl) {
                    return (Some(sl.to_string()), prefix, false);
                }
            }
            (Some(folder_name.to_string()), prefix, true)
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
async fn generate_branch_slug_via_cli(
    _hub: &Arc<Hub>,
    _session_tool: ToolKind,
    _account_id: Option<&str>,
    _source_text: &str,
) -> Option<String> {
    None
}

#[cfg(not(test))]
async fn generate_branch_slug_via_cli(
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
    let prompt = format!(
        "Generate a concise English git branch slug for this coding task. \
         Rules: 2 to 5 lowercase ASCII kebab-case words (a-z, 0-9, -), no slashes or prefixes like feat/ or yi/, output ONLY the slug and nothing else.\n\nTask:\n{snippet}"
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
            return crate::gitops::parse_generated_branch_slug(&String::from_utf8_lossy(&output.stdout));
        }
    }
    None
}
