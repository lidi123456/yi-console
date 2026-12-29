//! Cross-session search, sidebar ordering, slash-command/skill caching, subagent task events, native plan sync, and backlog/snapshot queries.

use super::*;

impl Hub {
    /// Delegate native disk task-plan synchronization to the session's `AiAgent`.
    pub(crate) fn sync_native_plan_dir(&self, id: &str, gen: u64, config_dir: &Path) -> bool {
        let Ok(info) = self.info(id) else {
            return false;
        };
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve_session(&info, &settings) else {
            return false;
        };
        agent.sync_native_plan_dir(self, id, gen, config_dir)
    }

    /// Persist & emit a native disk-backed task-plan snapshot if changed.
    /// Returns whether the native task list owns this session's plan, even if the last read needs retrying.
    pub(crate) fn sync_native_plan_snapshot(
        &self,
        id: &str,
        gen: u64,
        dir: PathBuf,
        entries: Option<Vec<PlanEntry>>,
    ) -> bool {
        let Ok(rt) = self.get(id) else { return false };
        let previous = {
            let turn_rt = rt.turn.lock().unwrap();
            turn_rt
                .native_plan
                .as_ref()
                .filter(|(path, _)| *path == dir)
                .map(|(_, entries)| entries.clone())
        };
        let Some(entries) = entries else {
            return previous.is_some();
        };
        if rt.proc.lock().unwrap().generation != gen {
            return false;
        }
        if previous.as_ref().is_some_and(|last| last == &entries) {
            return true;
        }
        let event = EventBody::Plan { entries: entries.clone(), session_scoped: true };
        if previous.is_some() || self.store.last_plan(id).ok().flatten().as_ref() != Some(&event) {
            self.emit(id, gen, event);
        }
        if rt.proc.lock().unwrap().generation == gen {
            rt.turn.lock().unwrap().native_plan = Some((dir, entries));
        }
        true
    }

    /// Stop a background task when supported by the tool
    pub fn stop_task(&self, id: &str, task_id: &str) -> Result<()> {
        let rt = self.get(id)?;
        let Some(task) = rt.info.lock().unwrap().background_tasks.iter().find(|t| t.id == task_id).cloned() else {
            return Err(AppError::coded(error_codes::NOT_FOUND, "bgTask.alreadyEnded", "Background task has already ended").into());
        };
        if task.unstoppable {
            return Err(AppError::unsupported("bgTask.unstoppable", "This background task cannot be stopped externally").into());
        }
        let tx = self.running_tx(&rt).ok_or_else(|| AppError::i18n("session.ended", "Session has ended"))?;
        tx.send(AdapterCmd::StopTask(task_id.to_string()))
            .map_err(|_| AppError::i18n("session.ended", "Session has ended").into())
    }

    /// Read structured read-only activity for a running or historical subagent (`session.taskEvents`).
    pub fn task_events(&self, id: &str, task_id: &str, limit: Option<usize>) -> Result<TaskEventsResponse> {
        if !crate::adapters::is_valid_task_id(task_id) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bgTask.invalidId",
                "Invalid background task identifier",
            )
            .into());
        }
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        let mem = {
            let map = rt.subagents.lock().unwrap();
            map.get(task_id)
                .or_else(|| map.values().find(|r| r.aliases.iter().any(|a| a == task_id)))
                .cloned()
        };
        let canonical_id = mem
            .as_ref()
            .map(|m| m.task_id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(task_id);
        let bg_task = info
            .background_tasks
            .iter()
            .find(|t| t.id == canonical_id || t.id == task_id || t.tool_use_id.as_deref() == Some(task_id))
            .cloned();
        let cap = limit.unwrap_or(300).clamp(1, MAX_SUBAGENT_LIVE_EVENTS);
        let data_dir = info
            .account_id
            .as_deref()
            .filter(|a| !a.is_empty())
            .zip(info.agent_id())
            .map(|(aid, agent_id)| self.accounts.profile_home(&agent_id, aid));

        let mem_events = |m: &SubagentRecord| -> (Vec<Event>, bool) {
            let total = m.events.len();
            if total > cap {
                (m.events.iter().skip(total - cap).cloned().collect(), true)
            } else {
                (m.events.iter().cloned().collect(), m.truncated)
            }
        };

        let mut resp = TaskEventsResponse {
            task_id: canonical_id.to_string(),
            agent: info.agent_id(),
            tool: info.tool,
            status: if bg_task.is_some() {
                "running".into()
            } else {
                mem.as_ref()
                    .map(|m| m.status.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".into())
            },
            description: bg_task
                .as_ref()
                .map(|b| b.description.clone())
                .filter(|d| !d.is_empty())
                .or_else(|| mem.as_ref().map(|m| m.description.clone()).filter(|d| !d.is_empty()))
                .unwrap_or_default(),
            prompt: mem.as_ref().and_then(|m| m.prompt.clone()),
            started_at: bg_task
                .as_ref()
                .map(|b| b.started_at)
                .or_else(|| mem.as_ref().and_then(|m| m.started_at)),
            ended_at: if bg_task.is_some() {
                None
            } else {
                mem.as_ref().and_then(|m| m.ended_at)
            },
            tool_uses: bg_task
                .as_ref()
                .and_then(|b| b.tool_uses)
                .or_else(|| mem.as_ref().and_then(|m| m.tool_uses)),
            total_tokens: bg_task
                .as_ref()
                .and_then(|b| b.total_tokens)
                .or_else(|| mem.as_ref().and_then(|m| m.total_tokens)),
            missing: false,
            truncated: false,
            source: mem.as_ref().and_then(|m| m.source.clone()),
            events: vec![],
        };

        let settings = self.settings.read().unwrap().clone();
        let agent_opt = self.agents.resolve_session(&info, &settings);
        let sub_driver = agent_opt.as_ref().and_then(|a| a.subagent_logs());
        let out_file = bg_task
            .as_ref()
            .and_then(|b| b.output_file.as_deref())
            .or_else(|| mem.as_ref().and_then(|m| m.output_file.as_deref()));

        if let Some(m) = mem
            .as_ref()
            .filter(|m| !m.events.is_empty() && sub_driver.is_some_and(|s| s.prefer_memory_over_disk()))
        {
            let (evs, tr) = mem_events(m);
            resp.events = evs;
            resp.truncated = tr;
            if resp.source.is_none() {
                resp.source = sub_driver.and_then(|s| s.memory_source_label(canonical_id));
            }
        } else if let Some(d) = sub_driver.and_then(|s| {
            s.read_disk_log(&info, data_dir.as_deref(), canonical_id, out_file, cap)
        }) {
            if !d.events.is_empty() || mem.as_ref().is_none_or(|m| m.events.is_empty()) {
                resp.events = d.events;
                resp.truncated = d.truncated;
            } else if let Some(m) = mem.as_ref() {
                let (evs, tr) = mem_events(m);
                resp.events = evs;
                resp.truncated = tr;
            }
            if resp.prompt.is_none() {
                resp.prompt = d.prompt;
            }
            if resp.started_at.is_none() {
                resp.started_at = d.started_at;
            }
            if resp.status != "running" && resp.ended_at.is_none() {
                resp.ended_at = d.ended_at;
            }
            if d.tool_uses > 0 {
                resp.tool_uses = Some(resp.tool_uses.unwrap_or(0).max(d.tool_uses));
            }
            if let Some(tok) = d.total_tokens {
                resp.total_tokens = Some(resp.total_tokens.unwrap_or(0).max(tok));
            }
            if d.source.is_some() {
                resp.source = d.source;
            }
            if resp.status == "unknown" {
                resp.status = "completed".into();
            }
        } else if let Some(m) = mem.as_ref().filter(|m| !m.events.is_empty()) {
            let (evs, tr) = mem_events(m);
            resp.events = evs;
            resp.truncated = tr;
        } else if bg_task.is_none() {
            resp.missing = true;
        }
        Ok(resp)
    }

    /// Global search: messages whose text contains all query terms, with session metadata and snippet
    pub fn search(&self, q: &str, limit: usize) -> Result<Value> {
        self.search_with_role(q, SearchMessageRole::All, limit)
    }

    /// Global message search with optional role filtering (`all` / `user` / `assistant`)
    pub fn search_with_role(&self, q: &str, role: SearchMessageRole, limit: usize) -> Result<Value> {
        let tokens = crate::store::tokenize_search_query(q);
        if tokens.is_empty() {
            return Ok(json!([]));
        }
        let hits = self.store.search_messages(q, role, limit)?;
        let sessions = self.sessions.lock().unwrap();
        let out: Vec<Value> = hits
            .into_iter()
            .filter_map(|(sid, seq, ts, body)| {
                let rt = sessions.get(&sid)?;
                let info = rt.info.lock().unwrap();
                if info.parent_id.is_some() {
                    return None;
                }
                let (kind, text) = match &body {
                    EventBody::UserMessage { text, .. } => ("user", text.as_str()),
                    EventBody::AssistantText { text, .. } => ("assistant", text.as_str()),
                    _ => return None,
                };
                let mut hit = json!({
                    "sessionId": sid, "seq": seq, "ts": ts, "kind": kind,
                    "title": info.title, "agent": info.session_kind_str(), "tool": info.tool, "cwd": info.cwd,
                    "snippet": around_tokens(text, &tokens, 45, 75),
                });
                if let Some(obj) = hit.as_object_mut() {
                    if let Some(ref acp_id) = info.acp_agent_id {
                        obj.insert("acpAgentId".into(), json!(acp_id));
                    }
                    if let Some(ref acp_name) = info.acp_agent_name {
                        obj.insert("acpAgentName".into(), json!(acp_name));
                    }
                }
                Some(hit)
            })
            .collect();
        Ok(json!(out))
    }

    /// Session-level search over cleaned user messages: at most one (latest) hit per distinct session,
    /// ordered by latest matching message timestamp descending.
    pub fn search_sessions(
        &self,
        q: &str,
        scope: SearchSessionScope,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>> {
        let tokens = crate::store::tokenize_search_query(q);
        if tokens.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let hits = self.store.search_user_message_sessions(q, scope, limit)?;
        let sessions = self.sessions.lock().unwrap();
        let out = hits
            .into_iter()
            .filter_map(|(sid, seq, ts, text, match_count)| {
                let rt = sessions.get(&sid)?;
                let info = rt.info.lock().unwrap();
                if info.parent_id.is_some() || info.workspace_dir.is_some() || info.side_chat {
                    return None;
                }
                match scope {
                    SearchSessionScope::Host => {
                        if info.bot.is_some() {
                            return None;
                        }
                    }
                    SearchSessionScope::All => {
                        if info.bot.as_ref().is_some_and(|b| b.role == "task") {
                            return None;
                        }
                    }
                }
                Some(SessionSearchHit {
                    session_id: sid,
                    seq,
                    ts,
                    snippet: around_tokens(&text, &tokens, 14, 52),
                    match_count,
                })
            })
            .collect();
        Ok(out)
    }

    /// Search messages across an explicit set of readable `session_ids` (including side chats and review chats).
    pub fn search_in_sessions(&self, session_ids: &[String], q: &str, limit: usize) -> Result<Vec<Value>> {
        let hits = self.store.search_in_sessions(session_ids, q, limit)?;
        let sessions = self.sessions.lock().unwrap();
        let out: Vec<Value> = hits
            .into_iter()
            .filter_map(|(sid, seq, ts, body)| {
                let rt = sessions.get(&sid)?;
                let info = rt.info.lock().unwrap();
                let (kind, text) = match &body {
                    EventBody::UserMessage { text, .. } => ("user", text.as_str()),
                    EventBody::AssistantText { text, .. } => ("assistant", text.as_str()),
                    _ => return None,
                };
                let mut hit = json!({
                    "sessionId": sid, "seq": seq, "ts": ts, "kind": kind,
                    "title": info.title, "agent": info.session_kind_str(), "tool": info.tool, "cwd": info.cwd,
                    "parentId": info.parent_id, "sideChat": info.side_chat,
                    "snippet": around(text, q, 60),
                });
                if let Some(obj) = hit.as_object_mut() {
                    if let Some(ref acp_id) = info.acp_agent_id {
                        obj.insert("acpAgentId".into(), json!(acp_id));
                    }
                    if let Some(ref acp_name) = info.acp_agent_name {
                        obj.insert("acpAgentName".into(), json!(acp_name));
                    }
                }
                Some(hit)
            })
            .collect();
        Ok(out)
    }

    pub fn pin(&self, id: &str, pinned: bool) -> Result<()> {
        let rt = self.get(id)?;
        self.persist_info(&rt, |i| {
            i.pinned = pinned;
            true
        })?;
        // Remove unpinned sessions from the pinned order list so a later re-pin lands at the top,
        // while keeping their slot in `groups` / `browsers` intact so unpinning restores their workspace position.
        if !pinned {
            let _guard = self.sidebar_order_write.lock().unwrap();
            let mut cur = self.store.load_sidebar_order()?;
            let before = cur.pinned.len();
            cur.pinned.retain(|x| x != id);
            if cur.pinned.len() != before {
                cur.rev = cur.rev.saturating_add(1);
                self.store.save_sidebar_order(&cur)?;
                self.broadcast_sidebar_order(&cur);
            }
        }
        Ok(())
    }

    pub fn get_sidebar_order(&self) -> Result<SidebarOrder> {
        self.store.load_sidebar_order()
    }

    pub fn set_sidebar_order(&self, params: SidebarOrderSetParams) -> Result<SidebarOrder> {
        const MAX_IDS: usize = 5000;
        let _guard = self.sidebar_order_write.lock().unwrap();
        let mut cur = self.store.load_sidebar_order()?;
        if let Some(exp) = params.expected_rev {
            if exp != cur.rev {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "sidebar.orderConflict",
                    format!("Sidebar order changed on another device (expected rev {exp}, current rev {})", cur.rev),
                )
                .param("expectedRev", exp)
                .param("currentRev", cur.rev)
                .into());
            }
        }

        let dedup = |ids: Vec<String>| -> Vec<String> {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for raw in ids {
                let id = raw.trim();
                if id.is_empty() || !seen.insert(id.to_string()) {
                    continue;
                }
                out.push(id.to_string());
                if out.len() >= MAX_IDS {
                    break;
                }
            }
            out
        };

        let dedup_dirs = |dirs: Vec<String>| -> Vec<String> {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for raw in dirs {
                let key = norm_dir_key(&raw);
                if key.is_empty() || !seen.insert(key.clone()) {
                    continue;
                }
                out.push(key);
                if out.len() >= MAX_IDS {
                    break;
                }
            }
            out
        };

        match params.scope {
            SidebarOrderScope::Pinned => {
                if params.reset {
                    cur.pinned.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for pinned sidebar order update",
                        )
                    })?;
                    cur.pinned = dedup(ids);
                }
            }
            SidebarOrderScope::Dirs => {
                if params.reset {
                    cur.dirs.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for directory sidebar order update",
                        )
                    })?;
                    cur.dirs = dedup_dirs(ids);
                }
            }
            SidebarOrderScope::Browsers => {
                if params.reset {
                    cur.browsers.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for browser sidebar order update",
                        )
                    })?;
                    cur.browsers = dedup(ids);
                }
            }
            SidebarOrderScope::Dir => {
                let raw_dir = params.dir.as_deref().unwrap_or("");
                let key = norm_dir_key(raw_dir);
                if key.is_empty() {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "sidebar.invalidOrderDir",
                        "Directory path is required for dir sidebar order update",
                    )
                    .into());
                }
                if params.reset {
                    cur.groups.remove(&key);
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for directory session order update",
                        )
                    })?;
                    let cleaned = dedup(ids);
                    if cleaned.is_empty() {
                        cur.groups.remove(&key);
                    } else {
                        cur.groups.insert(key, cleaned);
                    }
                }
            }
            SidebarOrderScope::Flat => {
                if params.reset {
                    cur.flat.clear();
                } else {
                    let ids = params.ids.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing ids for flat sidebar order update",
                        )
                    })?;
                    cur.flat = dedup(ids);
                }
            }
            SidebarOrderScope::All => {
                if params.reset {
                    cur.pinned.clear();
                    cur.dirs.clear();
                    cur.browsers.clear();
                    cur.flat.clear();
                    cur.groups.clear();
                } else {
                    let incoming = params.order.ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "sidebar.invalidOrderPayload",
                            "Missing order payload for full sidebar order update",
                        )
                    })?;
                    cur.pinned = dedup(incoming.pinned);
                    cur.dirs = dedup_dirs(incoming.dirs);
                    cur.browsers = dedup(incoming.browsers);
                    cur.flat = dedup(incoming.flat);
                    cur.groups.clear();
                    for (raw_dir, ids) in incoming.groups {
                        let key = norm_dir_key(&raw_dir);
                        if key.is_empty() {
                            continue;
                        }
                        let cleaned = dedup(ids);
                        if !cleaned.is_empty() {
                            cur.groups.insert(key, cleaned);
                        }
                    }
                }
            }
        }

        // Lazily prune deleted sessions and empty directories while preserving pinned sessions
        // inside their original `groups[dir]`, `browsers`, and `flat` lists so unpinning restores their slot.
        let mut live_all: HashSet<String> = HashSet::new();
        let mut live_pinned: HashSet<String> = HashSet::new();
        let mut live_browsers: HashSet<String> = HashSet::new();
        let mut live_dir_by_sid: HashMap<String, String> = HashMap::new();
        let mut live_dirs: HashSet<String> = HashSet::new();
        {
            let map = self.sessions.lock().unwrap();
            for rt in map.values() {
                let info = rt.info.lock().unwrap();
                if info.parent_id.is_some()
                    || info.workspace_dir.is_some()
                    || info.bot.is_some()
                    || info.side_chat
                {
                    continue;
                }
                live_all.insert(info.id.clone());
                if info.pinned {
                    live_pinned.insert(info.id.clone());
                }
                if info.tool == ToolKind::Browser {
                    live_browsers.insert(info.id.clone());
                } else {
                    let dir = session_project_dir_key(&info);
                    if !dir.is_empty() {
                        live_dirs.insert(dir.clone());
                        live_dir_by_sid.insert(info.id.clone(), dir);
                    }
                }
            }
        }
        cur.pinned.retain(|id| live_pinned.contains(id));
        cur.browsers.retain(|id| live_browsers.contains(id));
        cur.flat.retain(|id| live_all.contains(id));
        cur.dirs.retain(|d| live_dirs.contains(d));
        cur.groups.retain(|dir, ids| {
            if !live_dirs.contains(dir) {
                return false;
            }
            ids.retain(|id| live_dir_by_sid.get(id).is_some_and(|d| d == dir));
            !ids.is_empty()
        });

        cur.rev = cur.rev.saturating_add(1);
        self.store.save_sidebar_order(&cur)?;
        self.broadcast_sidebar_order(&cur);
        Ok(cur)
    }

    fn broadcast_sidebar_order(&self, order: &SidebarOrder) {
        if let Ok(params) = serde_json::to_value(order) {
            let _ = self.bus.send(Arc::new(Outbound {
                session_id: None,
                method: methods::EV_SIDEBAR_ORDER_UPDATED,
                params,
            }));
        }
    }

    pub(super) fn is_skill_invocation(&self, rt: &Arc<SessionRt>, info: &SessionInfo, text: &str) -> bool {
        let Some(tok) = text.trim_start().split_whitespace().next() else {
            return false;
        };
        let Some(name) = tok.strip_prefix('/').filter(|s| !s.is_empty()) else {
            return false;
        };
        let agent_key = session_command_agent_key(info);
        let eff_acc = info
            .agent_id()
            .map(|aid| self.agent_model_scope(&aid, info.account_id.as_deref()))
            .unwrap_or_else(|| self.model_scope(info.tool, info.account_id.as_deref(), info.acp_agent_id.as_deref()));
        let expected_key = command_cache_key(&agent_key, &info.cwd, eff_acc.as_deref());
        let live_cmds = {
            let proc = rt.proc.lock().unwrap();
            if proc.commands_key.as_deref() == Some(expected_key.as_str()) {
                proc.commands.clone()
            } else {
                vec![]
            }
        };
        let cmds = if !live_cmds.is_empty() {
            live_cmds
        } else {
            self.cached_commands(&agent_key, &info.cwd, eff_acc.as_deref())
                .unwrap_or_default()
        };
        if let Some(entry) = cmds.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
            return entry.kind.as_deref() == Some("skill");
        }
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve_session(info, &settings) else {
            return false;
        };
        let Some(skills) = agent.skills() else {
            return false;
        };
        let cfg_dir = skills.skill_config_dir(&self.accounts, eff_acc.as_deref());
        skills
            .scan_local_skills(Path::new(&info.cwd), cfg_dir.as_deref(), self.accounts.home_dir())
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(name))
    }

    /// Read-only local/cached skill name check usable before a `SessionRt` exists (e.g. `Hub::create`
    /// worktree branch seed derivation). Never invokes account launch env preparation or CLI probes.
    pub(super) fn is_skill_name_for_draft(
        &self,
        agent: &dyn crate::agents::AiAgent,
        cwd: &str,
        resolved_account_id: Option<&str>,
        cache_scope: Option<&str>,
        name: &str,
    ) -> bool {
        let agent_key = agent.id().as_str();
        if let Some(cached) = self.cached_commands(agent_key, cwd, cache_scope) {
            if let Some(entry) = cached.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
                return entry.kind.as_deref() == Some("skill");
            }
        }
        // Local SKILL.md skills take priority over persisted built-in meta commands of the same
        // name, matching `skills::merge_cold_commands` and `Hub::is_skill_invocation`.
        if let Some(skills) = agent.skills() {
            let cfg_dir = skills.skill_config_dir(&self.accounts, resolved_account_id);
            if skills
                .scan_local_skills(Path::new(cwd), cfg_dir.as_deref(), self.accounts.home_dir())
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(name))
            {
                return true;
            }
        }
        if let Ok(persisted) = self.store.load_tool_commands(agent_key) {
            if let Some(entry) = persisted.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
                return entry.kind.as_deref() == Some("skill");
            }
        }
        false
    }

    /// Pure read-only account identity resolution for command queries and pre-create validation.
    /// Uses only `resolve_id` / `model_policy().cache_scope(self, None)` and never calls
    /// `accounts.resolve`, `accounts.resolve_exact`, or `accounts.activate`.
    pub(super) fn resolve_command_account_readonly(
        &self,
        agent: &dyn crate::agents::AiAgent,
        requested: Option<&str>,
    ) -> Result<ResolvedCommandAccount> {
        let req = requested.map(str::trim).filter(|s| !s.is_empty());
        if agent.accounts().is_none() {
            return Ok(ResolvedCommandAccount {
                identity: crate::agents::CommandProbeIdentity::System,
                resolved_account_id: None,
                cache_scope: agent.model_policy().cache_scope(self, None),
            });
        }
        match req {
            Some(req_id) => {
                let id = self
                    .accounts
                    .resolve_id(agent.id(), Some(req_id))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "account.selectedNotFound",
                            format!("Selected account not found: {req_id}"),
                        )
                        .param("id", req_id)
                    })?;
                Ok(ResolvedCommandAccount {
                    identity: crate::agents::CommandProbeIdentity::Account(id.clone()),
                    resolved_account_id: Some(id.clone()),
                    cache_scope: Some(id),
                })
            }
            None => match self.accounts.resolve_id(agent.id(), None) {
                Some(id) => Ok(ResolvedCommandAccount {
                    identity: crate::agents::CommandProbeIdentity::Account(id.clone()),
                    resolved_account_id: Some(id.clone()),
                    cache_scope: Some(id),
                }),
                None => Ok(ResolvedCommandAccount {
                    identity: crate::agents::CommandProbeIdentity::System,
                    resolved_account_id: None,
                    cache_scope: None,
                }),
            },
        }
    }

    /// Construct a top-level draft `SessionInfo` for evaluating `console_mcp::commands`
    /// availability before a session exists.
    fn draft_session_info_for_commands(
        agent: &dyn crate::agents::AiAgent,
        cwd: &str,
        mode: SessionMode,
        permission_mode: Option<&str>,
    ) -> SessionInfo {
        let agent_id = agent.id().clone();
        let allowed_perm = permission_mode
            .map(str::trim)
            .filter(|m| !m.is_empty() && agent.permission_modes(mode).contains(m))
            .map(str::to_string);
        SessionInfo {
            id: String::new(),
            agent: Some(agent_id.clone()),
            tool: agent_id.legacy_tool_fallback(),
            mode,
            cwd: cwd.to_string(),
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
            permission_mode: allowed_perm,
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
            account_id: None,
            account_label: None,
            checkpoints: vec![],
            review: None,
            collab: None,
            worktree: None,
            browser: None,
            acp_agent_id: agent_id.custom_acp_slug().map(str::to_string),
            acp_agent_name: None,
            ai_dispatched: false,
            user_taken_over: false,
            active_schedule_count: 0,
            schedule_count: None,
        }
    }

    fn resolve_cold_commands(
        &self,
        agent: &Arc<dyn crate::agents::AiAgent>,
        cwd: &str,
        acc: ResolvedCommandAccount,
        is_running: bool,
    ) -> CommandLookup {
        let agent_key = agent.id().as_str();
        if let Some(cached) = self.cached_commands(agent_key, cwd, acc.cache_scope.as_deref()) {
            return CommandLookup::Ready(cached);
        }
        if !is_running
            && agent.probe().is_some_and(|p| p.has_cold_commands_probe())
            && Path::new(cwd).is_dir()
        {
            return CommandLookup::NeedsProbe {
                agent_id: agent.id().clone(),
                cwd: cwd.to_string(),
                identity: acc.identity,
                cache_scope: acc.cache_scope,
            };
        }
        let mut base = self
            .store
            .load_tool_commands(agent_key)
            .unwrap_or_default();
        if base.is_empty() {
            base = agent.default_slash_commands();
        }
        if let Some(skills) = agent.skills() {
            let cfg_dir = skills.skill_config_dir(&self.accounts, acc.resolved_account_id.as_deref());
            let local = skills.scan_local_skills(
                Path::new(cwd),
                cfg_dir.as_deref(),
                self.accounts.home_dir(),
            );
            return CommandLookup::Ready(crate::skills::merge_cold_commands(base, &local));
        }
        CommandLookup::Ready(base)
    }

    fn resolve_session_commands(&self, id: &str) -> Result<CommandLookup> {
        let rt = self.get(id)?;
        let info = rt.info.lock().unwrap().clone();
        if info.mode != SessionMode::Structured {
            return Ok(CommandLookup::Ready(vec![]));
        }
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve_session(&info, &settings) else {
            return Ok(CommandLookup::Ready(vec![]));
        };
        let acc = match self.resolve_command_account_readonly(agent.as_ref(), info.account_id.as_deref()) {
            Ok(a) => a,
            // Existing session whose saved account was later deleted: degrade safely to agent defaults
            // without probing another active account or polluting shared caches.
            Err(_) => return Ok(CommandLookup::Ready(agent.default_slash_commands())),
        };
        let agent_key = session_command_agent_key(&info);
        let cwd = info.cwd.clone();
        let expected_key = command_cache_key(&agent_key, &cwd, acc.cache_scope.as_deref());
        let (c, is_running) = {
            let proc = rt.proc.lock().unwrap();
            let running = proc.running_tx().is_some();
            let cmds = if proc.commands_key.as_deref() == Some(expected_key.as_str()) {
                proc.commands.clone()
            } else {
                vec![]
            };
            (cmds, running)
        };
        if !c.is_empty() {
            return Ok(CommandLookup::Ready(c));
        }
        Ok(self.resolve_cold_commands(&agent, &cwd, acc, is_running))
    }

    fn resolve_agent_commands(&self, q: &AgentCommandsQuery) -> Result<AgentCommandLookup> {
        if q.mode != SessionMode::Structured {
            return Ok(AgentCommandLookup {
                draft_info: None,
                lookup: CommandLookup::Ready(vec![]),
            });
        }
        let settings = self.settings.read().unwrap().clone();
        let Some(agent) = self.agents.resolve(&q.agent_id, &settings) else {
            return Ok(AgentCommandLookup {
                draft_info: None,
                lookup: CommandLookup::Ready(vec![]),
            });
        };
        let acc = self.resolve_command_account_readonly(agent.as_ref(), q.account_id.as_deref())?;
        let cwd_str = q.cwd.display().to_string();
        let draft_info = Self::draft_session_info_for_commands(
            agent.as_ref(),
            &cwd_str,
            q.mode,
            q.permission_mode.as_deref(),
        );
        let lookup = self.resolve_cold_commands(&agent, &cwd_str, acc, false);
        Ok(AgentCommandLookup {
            draft_info: Some(draft_info),
            lookup,
        })
    }

    async fn run_cold_commands_probe(
        self: &Arc<Self>,
        agent_id: AgentId,
        cwd: String,
        identity: crate::agents::CommandProbeIdentity,
        cache_scope: Option<String>,
    ) -> Result<Vec<SlashCommand>> {
        let key = command_cache_key(agent_id.as_str(), &cwd, cache_scope.as_deref());
        let hub = Arc::clone(self);
        let cache_key = key.clone();
        self.command_flights
            .run(key, move || async move {
                // Re-check memory cache, agent availability, and read-only account existence
                // after acquiring the concurrency permit.
                if let Some(cached) =
                    hub.cached_commands(agent_id.as_str(), &cwd, cache_scope.as_deref())
                {
                    return Ok(cached);
                }
                let settings = hub.settings.read().unwrap().clone();
                let Some(agent) = hub.agents.resolve(&agent_id, &settings) else {
                    return Ok(vec![]);
                };
                if let crate::agents::CommandProbeIdentity::Account(ref aid) = identity {
                    if hub.accounts.resolve_id(&agent_id, Some(aid)).is_none() {
                        return Err(AppError::coded(
                            error_codes::NOT_FOUND,
                            "account.selectedNotFound",
                            format!("Selected account not found: {aid}"),
                        )
                        .param("id", aid.as_str())
                        .into());
                    }
                }
                let Some(fut) = agent
                    .probe()
                    .and_then(|p| p.probe_cold_commands(&hub, &cwd, identity.clone()))
                else {
                    return Ok(agent.default_slash_commands());
                };
                let merged = fut.await?;
                let filtered = crate::skills::filter_cacheable_builtin_commands(&merged);
                if !filtered.is_empty() {
                    let hub_save = Arc::clone(&hub);
                    let agent_key_save = agent_id.as_str().to_string();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = hub_save.store.save_tool_commands(
                            &agent_key_save,
                            &filtered,
                            crate::store::CommandCacheSource::Probe,
                        );
                    })
                    .await;
                }
                hub.tool_commands
                    .lock()
                    .unwrap()
                    .insert(cache_key, merged.clone());
                Ok(merged)
            })
            .await
    }

    /// Merge dynamically authorized Yi Console internal slash commands onto a session's command
    /// list at return time only (never persisted into `proc.commands`, `hub.tool_commands`, or SQLite).
    fn append_console_slash_commands(&self, id: &str, cmds: Vec<SlashCommand>) -> Vec<SlashCommand> {
        let Ok(info) = self.info(id) else {
            return cmds;
        };
        if info.mode != SessionMode::Structured {
            return vec![];
        }
        let console_cmds = crate::console_mcp::commands::available_commands_for_session(self, &info);
        crate::console_mcp::commands::merge_console_commands(cmds, console_cmds)
    }

    /// Slash commands: raw tool/skill commands reported on this start or from cache (test helper).
    #[allow(dead_code)]
    pub fn session_commands(&self, id: &str) -> Result<Vec<SlashCommand>> {
        match self.resolve_session_commands(id)? {
            CommandLookup::Ready(cmds) => Ok(cmds),
            CommandLookup::NeedsProbe { agent_id, .. } => {
                let settings = self.settings.read().unwrap().clone();
                Ok(self
                    .agents
                    .resolve(&agent_id, &settings)
                    .map(|a| a.default_slash_commands())
                    .unwrap_or_default())
            }
        }
    }

    /// Async slash commands + skills query for an existing session: invokes
    /// `AgentProbe::probe_cold_commands` once on demand for stopped/cold sessions without a cache.
    pub async fn session_commands_async(self: &Arc<Self>, id: &str) -> Result<Vec<SlashCommand>> {
        let hub_bg = Arc::clone(self);
        let sid = id.to_string();
        let lookup = tokio::task::spawn_blocking(move || hub_bg.resolve_session_commands(&sid))
            .await
            .map_err(|e| anyhow!("command lookup task failed: {e}"))??;
        let (agent_id, cwd, identity, cache_scope) = match lookup {
            CommandLookup::Ready(cmds) => return Ok(self.append_console_slash_commands(id, cmds)),
            CommandLookup::NeedsProbe {
                agent_id,
                cwd,
                identity,
                cache_scope,
            } => (agent_id, cwd, identity, cache_scope),
        };
        let base = match self
            .run_cold_commands_probe(agent_id.clone(), cwd, identity, cache_scope)
            .await
        {
            Ok(cmds) => cmds,
            Err(e) => {
                crate::warn!(
                    "failed to probe {} skill list on cold session: {e}",
                    agent_id.as_str()
                );
                let settings = self.settings.read().unwrap().clone();
                self.agents
                    .resolve(&agent_id, &settings)
                    .map(|a| a.default_slash_commands())
                    .unwrap_or_default()
            }
        };
        Ok(self.append_console_slash_commands(id, base))
    }

    /// Async pre-session slash commands + skills query (`agents.commands`).
    /// Reuses persisted/in-memory command caches, live local `SKILL.md` scanning, bounded cold
    /// probing, and dynamic `console_mcp::commands` merging without requiring a `sessionId`.
    pub async fn agent_commands_async(
        self: &Arc<Self>,
        query: AgentCommandsQuery,
    ) -> Result<Vec<SlashCommand>> {
        if query.mode != SessionMode::Structured {
            return Ok(vec![]);
        }
        let hub_bg = Arc::clone(self);
        let AgentCommandLookup { draft_info, lookup } =
            tokio::task::spawn_blocking(move || hub_bg.resolve_agent_commands(&query))
                .await
                .map_err(|e| anyhow!("agent command lookup task failed: {e}"))??;
        let base = match lookup {
            CommandLookup::Ready(cmds) => cmds,
            CommandLookup::NeedsProbe {
                agent_id,
                cwd,
                identity,
                cache_scope,
            } => {
                self.run_cold_commands_probe(agent_id, cwd, identity, cache_scope)
                    .await?
            }
        };
        let Some(info) = draft_info else {
            return Ok(base);
        };
        let console_cmds = crate::console_mcp::commands::available_commands_for_session(self, &info);
        Ok(crate::console_mcp::commands::merge_console_commands(
            base,
            console_cmds,
        ))
    }

    pub(super) fn cached_commands(
        &self,
        agent_key: &str,
        cwd: &str,
        effective_account: Option<&str>,
    ) -> Option<Vec<SlashCommand>> {
        let key = command_cache_key(agent_key, cwd, effective_account);
        self.tool_commands
            .lock()
            .unwrap()
            .get(&key)
            .filter(|c| !c.is_empty())
            .cloned()
    }

    /// Persist authoritative built-in slash commands captured by a clean `probe_dir()` probe.
    /// Classifies commands first so user-scope `SKILL.md` entries present on the host are filtered
    /// out before storing agent-wide built-in commands + bundled system skills.
    pub(crate) fn save_probed_tool_commands(
        &self,
        agent_id: &AgentId,
        raw_cmds: &[SlashCommand],
        account: Option<&str>,
    ) {
        if raw_cmds.is_empty() {
            return;
        }
        let mut cmds = raw_cmds.to_vec();
        let settings = self.settings.read().unwrap().clone();
        if let Some(agent) = self.agents.resolve(agent_id, &settings) {
            if let Some(skills) = agent.skills() {
                let cfg_dir = skills.skill_config_dir(&self.accounts, account);
                skills.classify_commands(
                    &mut cmds,
                    &crate::probe::probe_dir(),
                    cfg_dir.as_deref(),
                    self.accounts.home_dir(),
                );
            }
        }
        let filtered = crate::skills::filter_cacheable_builtin_commands(&cmds);
        if !filtered.is_empty() {
            let _ = self.store.save_tool_commands(
                agent_id.as_str(),
                &filtered,
                crate::store::CommandCacheSource::Probe,
            );
        }
    }

    /// Clear persisted, in-memory, and stopped-session cached slash commands for `agent_key`
    /// (called after CLI upgrades or custom ACP command/args changes/deletion).
    pub(crate) fn invalidate_tool_commands(&self, agent_key: &str) {
        let _ = self.store.delete_tool_commands(agent_key);
        let prefix = format!("{agent_key}|");
        self.tool_commands
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        let sessions: Vec<Arc<SessionRt>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        for rt in sessions {
            let mut proc = rt.proc.lock().unwrap();
            if proc.running_tx().is_none()
                && proc
                    .commands_key
                    .as_deref()
                    .is_some_and(|k| k.starts_with(&prefix))
            {
                proc.clear_commands();
            }
        }
    }

    pub fn backlog(&self, id: &str, since: i64) -> Result<Vec<Event>> {
        self.get(id)?;
        self.store.events_since(id, since, 20_000)
    }

    pub fn backlog_since_bounded(
        &self,
        id: &str,
        since: i64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        self.get(id)?;
        self.store.events_since_bounded(id, since, limit.min(20_000))
    }

    pub fn append_backlog_json(&self, id: &str, since: i64, out: &mut String) -> Result<i64> {
        self.get(id)?;
        self.store.append_events_since_json(id, since, 20_000, out)
    }

    pub fn append_backlog_since_bounded_json(
        &self,
        id: &str,
        since: i64,
        limit: usize,
        out: &mut String,
    ) -> Result<(bool, i64)> {
        self.get(id)?;
        self.store
            .append_events_since_bounded_json(id, since, limit.min(20_000), out)
    }

    /// The latest limit events (before empty) or the limit events before `before`, so long sessions don't have to be sent all at once on open.
    /// `limit == 0` returns an empty list plus whether any matching events exist (`hasMore`).
    pub fn backlog_tail(&self, id: &str, before: Option<i64>, limit: usize) -> Result<(Vec<Event>, bool)> {
        self.get(id)?;
        self.store.events_tail(id, before, limit.min(20_000))
    }

    pub fn append_backlog_tail_json(
        &self,
        id: &str,
        before: Option<i64>,
        limit: usize,
        out: &mut String,
    ) -> Result<(bool, i64)> {
        self.get(id)?;
        self.store.append_events_tail_json(id, before, limit.min(20_000), out)
    }

    pub fn user_messages(&self, id: &str) -> Result<Vec<UserMessageSummary>> {
        self.get(id)?;
        self.store.user_messages(id)
    }

    pub fn term_snapshot(&self, id: &str) -> Result<Vec<u8>> {
        let rt = self.get(id)?;
        let t = rt.term.lock().unwrap();
        let (a, b) = t.as_slices();
        Ok([a, b].concat())
    }

    /// Snapshot of currently in-progress (unfinalized) assistant text and thinking streams for `session.subscribe`.
    pub fn live_snapshot(&self, id: &str) -> Result<LiveStreamSnapshot> {
        let rt = self.get(id)?;
        let turn_rt = rt.turn.lock().unwrap();
        Ok(LiveStreamSnapshot {
            text: turn_rt.live_text.snapshot(),
            thinking: turn_rt.live_thinking.snapshot(),
        })
    }
}

/// Parameters for pre-session `agents.commands` lookup.
#[derive(Debug, Clone)]
pub struct AgentCommandsQuery {
    pub agent_id: AgentId,
    pub cwd: PathBuf,
    pub account_id: Option<String>,
    pub mode: SessionMode,
    pub permission_mode: Option<String>,
}

pub(super) struct ResolvedCommandAccount {
    pub(super) identity: crate::agents::CommandProbeIdentity,
    pub(super) resolved_account_id: Option<String>,
    pub(super) cache_scope: Option<String>,
}

const MAX_CONCURRENT_COLD_COMMAND_PROBES: usize = 2;
const MAX_TOTAL_INFLIGHT_COLD_COMMAND_FLIGHTS: usize = 10; // 2 active + 8 waiting distinct keys
const COLD_PROBE_SEMAPHORE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Clone)]
pub(super) enum CommandProbeError {
    App {
        code: i32,
        detail: Option<ErrorDetail>,
        message: String,
    },
    BusyTimeout,
    Other(String),
}

impl CommandProbeError {
    pub(super) fn from_anyhow(err: &anyhow::Error) -> Self {
        if let Some(app) = err.chain().find_map(|cause| cause.downcast_ref::<AppError>()) {
            Self::App {
                code: app.code,
                detail: app.detail.clone(),
                message: err.to_string(),
            }
        } else {
            Self::Other(err.to_string())
        }
    }

    pub(super) fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::App {
                code,
                detail,
                message,
            } => AppError {
                code,
                message,
                detail,
            }
            .into(),
            Self::BusyTimeout => AppError::coded(
                error_codes::INTERNAL,
                "session.commandsProbeBusy",
                "Command probe queue is busy; try again shortly",
            )
            .into(),
            Self::Other(msg) => anyhow!("{msg}"),
        }
    }
}

type CommandFlightRx = watch::Receiver<Option<std::result::Result<Vec<SlashCommand>, CommandProbeError>>>;

pub(super) struct FlightEntry {
    pub(super) id: u64,
    rx: CommandFlightRx,
}

pub(super) struct CommandFlights {
    pub(super) map: Mutex<HashMap<String, FlightEntry>>,
    next_id: AtomicU64,
    probe_semaphore: Arc<tokio::sync::Semaphore>,
    max_inflight: usize,
    wait_timeout: std::time::Duration,
}

impl Default for CommandFlights {
    fn default() -> Self {
        Self::with_limits(
            MAX_CONCURRENT_COLD_COMMAND_PROBES,
            MAX_TOTAL_INFLIGHT_COLD_COMMAND_FLIGHTS,
            COLD_PROBE_SEMAPHORE_WAIT,
        )
    }
}

struct CommandFlightGuard {
    flights: Arc<CommandFlights>,
    key: String,
    id: u64,
    armed: bool,
}

impl CommandFlightGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CommandFlightGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut map = self.flights.map.lock().unwrap();
        if map.get(&self.key).is_some_and(|e| e.id == self.id) {
            map.remove(&self.key);
        }
    }
}

impl CommandFlights {
    pub(super) fn with_limits(
        max_concurrent: usize,
        max_inflight: usize,
        wait_timeout: std::time::Duration,
    ) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            probe_semaphore: Arc::new(tokio::sync::Semaphore::new(max_concurrent.max(1))),
            max_inflight: max_inflight.max(1),
            wait_timeout,
        }
    }

    /// Deduplicate concurrent cold probes for the same `(agent, cwd, scope)` key while bounding
    /// cross-key concurrency and total in-flight distinct keys. Runs `work` in a spawned task so
    /// cancelling one caller does not abort other waiters.
    pub(super) async fn run<F, Fut>(
        self: &Arc<Self>,
        key: String,
        work: F,
    ) -> Result<Vec<SlashCommand>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Vec<SlashCommand>>> + Send + 'static,
    {
        let mut rx = {
            let mut map = self.map.lock().unwrap();
            if let Some(existing) = map.get(&key) {
                existing.rx.clone()
            } else {
                if map.len() >= self.max_inflight {
                    return Err(CommandProbeError::BusyTimeout.into_anyhow());
                }
                let flight_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                map.insert(
                    key.clone(),
                    FlightEntry {
                        id: flight_id,
                        rx: rx.clone(),
                    },
                );
                let mut guard = CommandFlightGuard {
                    flights: Arc::clone(self),
                    key: key.clone(),
                    id: flight_id,
                    armed: true,
                };
                let flights_for_task = Arc::clone(self);
                let sem = Arc::clone(&self.probe_semaphore);
                let wait_timeout = self.wait_timeout;
                drop(map);
                tokio::spawn(async move {
                    let _permit = match tokio::time::timeout(wait_timeout, sem.acquire_owned()).await
                    {
                        Ok(Ok(p)) => p,
                        Ok(Err(_)) | Err(_) => {
                            drop(guard);
                            let _ = tx.send(Some(Err(CommandProbeError::BusyTimeout)));
                            return;
                        }
                    };
                    // If every external Rust waiter future has been dropped while waiting for the
                    // semaphore (the map entry itself holds 1 receiver), skip starting `work`
                    // without risking guard re-lock or ABA deletion of a newer flight.
                    let abandoned = {
                        let mut map = flights_for_task.map.lock().unwrap();
                        if tx.receiver_count() <= 1 {
                            if map.get(&key).is_some_and(|e| e.id == flight_id) {
                                map.remove(&key);
                            }
                            guard.disarm();
                            true
                        } else {
                            false
                        }
                    };
                    if abandoned {
                        return;
                    }
                    let res = work()
                        .await
                        .map_err(|e| CommandProbeError::from_anyhow(&e));
                    drop(guard);
                    let _ = tx.send(Some(res));
                });
                rx
            }
        };
        loop {
            if let Some(res) = rx.borrow_and_update().clone() {
                return res.map_err(CommandProbeError::into_anyhow);
            }
            if rx.changed().await.is_err() {
                if let Some(res) = rx.borrow_and_update().clone() {
                    return res.map_err(CommandProbeError::into_anyhow);
                }
                return Err(AppError::i18n(
                    "session.skillQueryInterrupted",
                    "Skill list query was interrupted",
                )
                .into());
            }
        }
    }
}

pub(super) fn session_command_agent_key(info: &SessionInfo) -> String {
    info.agent_id()
        .map(|id| id.as_str().to_string())
        .unwrap_or_else(|| info.session_kind_str())
}

pub(super) fn spec_command_agent_key(spec: &StartSpec) -> String {
    if let Some(aid) = &spec.agent {
        return aid.as_str().to_string();
    }
    if let Some(slug) = spec.acp_agent_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return format!("acp:{slug}");
    }
    spec.tool.as_str().to_string()
}

/// Normalize a working directory strictly according to host OS rules (never guessing Windows rules
/// on Unix paths and never trimming significant leading/trailing whitespace from real paths).
pub(super) fn normalize_command_cwd(cwd: &str, is_windows: bool) -> String {
    if is_windows {
        let mut s = cwd.trim_start_matches(r"\\?\").replace('\\', "/");
        while s.len() > 1 && s.ends_with('/') {
            let is_drive_root =
                s.len() == 3 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':';
            if is_drive_root || s == "//" {
                break;
            }
            s.pop();
        }
        s.make_ascii_lowercase();
        s
    } else {
        let mut s = cwd.to_string();
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    }
}

pub(super) fn command_cache_key(agent_key: &str, cwd: &str, account_id: Option<&str>) -> String {
    let norm = normalize_command_cwd(cwd, cfg!(windows));
    format!("{agent_key}|{norm}|{}", account_id.unwrap_or(""))
}

enum CommandLookup {
    Ready(Vec<SlashCommand>),
    /// Structured query with no running process and no cached skill list yet for an agent supporting cold probe
    NeedsProbe {
        agent_id: AgentId,
        cwd: String,
        identity: crate::agents::CommandProbeIdentity,
        cache_scope: Option<String>,
    },
}

struct AgentCommandLookup {
    draft_info: Option<SessionInfo>,
    lookup: CommandLookup,
}

/// Take ctx characters on each side of the match and flatten into one line
fn around(text: &str, q: &str, ctx: usize) -> String {
    let ql = q.to_lowercase();
    if ql.is_empty() {
        around_tokens(text, &[], ctx, ctx)
    } else {
        around_tokens(text, &[ql], ctx, ctx)
    }
}

/// Flatten whitespace and take `before_ctx` characters before and `after_ctx` characters after the
/// earliest matched token (safe for any Unicode case-folding length changes).
fn around_tokens(text: &str, tokens_lower: &[String], before_ctx: usize, after_ctx: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = one.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let lower = one.to_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for tok in tokens_lower {
        if tok.is_empty() {
            continue;
        }
        if let Some(byte_idx) = lower.find(tok.as_str()) {
            let char_pos = lower[..byte_idx].chars().count().min(chars.len());
            let tok_chars = tok.chars().count();
            match best {
                Some((cur, _)) if char_pos >= cur => {}
                _ => best = Some((char_pos, tok_chars)),
            }
        }
    }
    let (pos, tok_len) = best.unwrap_or((0, 0));
    let start = pos.saturating_sub(before_ctx).min(chars.len());
    let end = pos.saturating_add(tok_len).saturating_add(after_ctx).min(chars.len());
    let mut s: String = chars[start..end].iter().collect();
    if start > 0 {
        s.insert(0, '…');
    }
    if end < chars.len() {
        s.push('…');
    }
    s
}
