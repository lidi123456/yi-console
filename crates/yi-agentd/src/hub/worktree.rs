use super::terminal::norm_cwd;
use super::*;

impl Hub {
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
                bail!("会话已删除");
            }
            if rt.clearing.load(Ordering::Acquire) {
                bail!("会话正在清空，请稍候");
            }
            if rt.transitioning.load(Ordering::Acquire) {
                bail!("会话正在切换模式，请稍候");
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
                bail!("Worktree 切换进行中，请稍候");
            }
            let busy_guard = Some(FlagGuard(&rt.worktree_busy));
            let cur = rt.info.lock().unwrap().clone();
            if cur.parent_id.is_some() || cur.side_chat || cur.review.is_some() || cur.mode != SessionMode::Structured || !cur.tool.has_process() || cur.tool == ToolKind::Shell {
                bail!("只有顶层 AI 对话会话支持切入独立 Worktree");
            }
            if cur.worktree.is_some() {
                bail!("当前会话已在独立 Worktree 中");
            }
            if matches!(cur.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                || !cur.background_tasks.is_empty()
                || rt.watch_active.load(std::sync::atomic::Ordering::Relaxed)
            {
                bail!("会话正在回复中，请等当前轮次结束后再切入 Worktree");
            }

            let settings = self.settings.read().unwrap().clone();
            let wt_root = crate::gitops::worktree_root(&settings);
            let explicit_name = name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let first_msg = if explicit_name.is_none() {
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
            let auto_rename_seed = if explicit_name.is_some() {
                None
            } else {
                let title_seed = Some(cur.title.as_str()).map(str::trim).filter(|s| !s.is_empty());
                title_seed.or(first_msg.as_deref()).map(str::to_string)
            };
            let folder_name = explicit_name
                .clone()
                .unwrap_or_else(|| derive_worktree_name(id, Some(&cur.title), first_msg.as_deref()));
            let (auto_slug, wt_prefix, wt_temp) = if let Some(n) = explicit_name {
                (Some(n), crate::gitops::effective_worktree_branch_prefix(&settings), false)
            } else {
                plan_session_worktree_naming(id, &settings, branch, auto_rename_seed.as_deref())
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
                bail!("会话已删除");
            }
            let retired = self.retire_idle_process(id, &rt, cur.mode);
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                crate::gitops::worktree_remove_best_effort(&wt_root, &wt_path, true, true);
                drop(busy_guard.take());
                bail!("会话已删除");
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
            let has_history = cur.external_id.is_some() || self.store.count_user_messages(id).unwrap_or(0) > 0;
            if has_history {
                let note = format!(
                    "This session moved in place from the main repository ({}) into an isolated Git worktree at {wt_path} on branch {} (based on {base_label}). Perform all further edits and commands inside this worktree directory.",
                    wt_meta.repo_root, wt_meta.branch
                );
                let handoff = self.workspace_handoff_digest(id, &note);
                rt.turn.lock().unwrap().pending_handoff = handoff;
            }
            rt.proc.lock().unwrap().restart_pending = false;
            crate::statusline::invalidate_session(id);
            self.broadcast_updated(&updated);
            drop(busy_guard.take());
            updated
        };
        self.emit(
            id,
            0,
            EventBody::System {
                text: format!("已切入独立 Worktree：{}（基于 {}）", wt_meta.branch, base_label),
            },
        );
        if wt_meta.temporary_branch {
            if let Some(seed) = auto_rename_seed.as_deref() {
                self.maybe_auto_rename_worktree(id, seed);
            }
        }
        Ok(updated)
    }

    /// Rename the Git branch bound to this session's worktree (`git branch -m`), keeping its directory intact
    pub fn rename_worktree_branch(self: &Arc<Self>, id: &str, new_branch: &str) -> Result<SessionInfo> {
        let rt = self.get(id)?;
        let cur = rt.info.lock().unwrap().clone();
        if cur.worktree.is_none() {
            bail!("当前会话没有绑定独立 Worktree");
        }
        let res = crate::gitops::rename_branch(&cur.cwd, None, new_branch, false)?;
        let old_branch = res["oldBranch"].as_str().unwrap_or("");
        let final_branch = res["branch"].as_str().unwrap_or(new_branch);
        let changed = res["changed"].as_bool().unwrap_or(false);
        self.sync_worktree_branch_for_cwd(&cur.cwd, final_branch);
        if changed {
            self.emit(
                id,
                0,
                EventBody::System {
                    text: format!("Worktree 分支已重命名：{old_branch} → {final_branch}"),
                },
            );
        }
        self.info(id)
    }

    /// Reconcile `SessionInfo.worktree.branch` for every session bound to the worktree checkout at `cwd`
    pub fn sync_worktree_branch_for_cwd(&self, cwd: &str, live_branch: &str) {
        let branch = live_branch.trim();
        if branch.is_empty() || branch == "HEAD" || branch == "HEAD（游离）" {
            return;
        }
        let raw_key = norm_cwd(cwd);
        let canon_key = canonical_cwd_key(cwd);
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in list {
            if let Some(info) = self.persist_info_best_effort(&rt, |i| {
                let matches_cwd = i.worktree.as_ref().is_some_and(|w| w.branch != branch)
                    && (norm_cwd(&i.cwd) == raw_key || canonical_cwd_key(&i.cwd) == canon_key);
                if matches_cwd {
                    if let Some(wt) = i.worktree.as_mut() {
                        wt.branch = branch.to_string();
                        wt.temporary_branch = false;
                        return true;
                    }
                }
                false
            }) {
                crate::statusline::invalidate_session(&info.id);
            }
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
        handle.spawn(async move {
            let cwd_bg = cwd.clone();
            if let Ok(Some(branch)) =
                tokio::task::spawn_blocking(move || crate::gitops::current_branch(Path::new(&cwd_bg))).await
            {
                hub.sync_worktree_branch_for_cwd(&cwd, &branch);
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
        let res = crate::gitops::rename_branch(&cur.cwd, Some(&wt.branch), &desired, true)?;
        let final_branch = res["branch"].as_str().unwrap_or(&desired);
        self.sync_worktree_branch_for_cwd(&cur.cwd, final_branch);
        Ok(res["changed"].as_bool().unwrap_or(false))
    }

    /// Automatically rename a temporary session worktree branch into a semantic English branch in the background
    pub(crate) fn maybe_auto_rename_worktree(self: &Arc<Self>, id: &str, source_text: &str) {
        let settings = self.settings.read().unwrap().clone();
        if !settings.worktree_auto_rename.unwrap_or(true) {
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
                    generate_branch_slug_via_cli(&hub, tool, account_id.as_deref(), &source)
                        .await
                        .or(det)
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

fn short_worktree_id(id: &str) -> String {
    let short_id: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    if short_id.is_empty() { "wt".to_string() } else { short_id }
}

/// Choose worktree branch planning: `(auto_slug, prefix, temporary_branch)`
pub(super) fn plan_session_worktree_naming(
    id: &str,
    settings: &DaemonSettings,
    explicit_branch: Option<&str>,
    seed_text: Option<&str>,
) -> (Option<String>, String, bool) {
    let prefix = crate::gitops::effective_worktree_branch_prefix(settings);
    if explicit_branch.map(str::trim).is_some_and(|s| !s.is_empty()) {
        return (None, prefix, false);
    }
    let seed = seed_text.map(str::trim).filter(|s| !s.is_empty());
    let semantic = seed.and_then(crate::gitops::derive_semantic_slug);
    if let (Some(src), Some(sl)) = (seed, semantic.as_deref()) {
        if crate::gitops::is_strong_ascii_slug(src, sl) {
            return (Some(sl.to_string()), prefix, false);
        }
    }
    let temp_slug = format!("s-{}", short_worktree_id(id));
    (Some(temp_slug), prefix, true)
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

/// Derive a short, safe worktree folder/branch suffix from session title/prompt + id
pub(super) fn derive_worktree_name(id: &str, title: Option<&str>, prompt: Option<&str>) -> String {
    let short_id = short_worktree_id(id);
    let source = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| prompt.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in source.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
            if slug.len() >= 20 {
                break;
            }
        } else if !slug.is_empty() && !last_dash && (ch.is_whitespace() || ch == '-' || ch == '_' || ch == '/') {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("s-{short_id}")
    } else {
        format!("{slug}-{short_id}")
    }
}
