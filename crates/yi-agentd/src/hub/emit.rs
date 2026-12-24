use super::models::{is_effort_alias, legacy_params};
use super::terminal::norm_cwd;
use super::*;

/// Outcome of reconciling a finalized `AssistantText` or `Thinking` event against previously
/// sealed pre-steer segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReconcileOutcome {
    /// Segment id had no sealed record; persist the original text unchanged.
    Unsealed(String),
    /// Segment id matched a sealed record and has non-empty trailing content to persist.
    Remainder(String),
    /// Segment id was fully covered by previously sealed event(s); skip duplicate persistence.
    Deduplicated,
}

fn tail_utf8_start(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return 0;
    }
    let mut cut = s.len() - max_bytes;
    while cut < s.len() && !s.is_char_boundary(cut) {
        cut += 1;
    }
    cut
}

pub(super) fn append_sealed_bytes(
    sealed_map: &mut HashMap<String, SealedSegment>,
    seg: &LiveStreamSegment,
    max_bytes: usize,
    bump_seal_count: bool,
) {
    if seg.text.is_empty() {
        return;
    }
    let seg_tail = &seg.text[tail_utf8_start(&seg.text, max_bytes)..];
    if seg_tail.is_empty() {
        return;
    }
    let entry = sealed_map.entry(seg.id.clone()).or_insert_with(|| SealedSegment {
        text: String::new(),
        truncated: false,
        seal_count: 0,
    });
    if bump_seal_count {
        entry.seal_count += 1;
    }
    if entry.text.is_empty() && !entry.truncated {
        entry.text.push_str(seg_tail);
        entry.truncated = seg.truncated || seg_tail.len() < seg.text.len();
        return;
    }
    if seg.truncated || seg_tail.len() < seg.text.len() {
        // New slice itself was head-drained (or exceeded `max_bytes`), so concatenating with prior text
        // would create a mid-gap. Keep only the latest continuous tail anchor bounded to `max_bytes`.
        entry.text.clear();
        entry.text.push_str(seg_tail);
        entry.truncated = true;
        return;
    }
    // `!seg.truncated`: `seg.text` is strictly contiguous after `entry.text` with zero gap.
    if !entry.truncated && entry.text.len().saturating_add(seg.text.len()) <= max_bytes {
        entry.text.push_str(&seg.text);
        return;
    }
    // Contiguous overflow (or extending an already truncated tail): slide the front window in place
    // so peak length stays <= `max_bytes` while preserving a full continuous tail anchor.
    let keep_from_entry = max_bytes.saturating_sub(seg_tail.len());
    let cut = tail_utf8_start(&entry.text, keep_from_entry);
    if cut > 0 {
        entry.text.drain(..cut);
    }
    entry.text.push_str(seg_tail);
    entry.truncated = true;
}

/// Record any remaining whitespace-only live segments into `sealed_*` without emitting
/// empty persisted events or bumping `seal_count`, preserving 100% byte continuity with
/// adapter-side text buffers across consecutive mid-turn steers, then clear `live_*`.
fn record_remaining_live_whitespace_and_clear(turn_rt: &mut TurnRt) {
    for seg in &turn_rt.live_thinking.segments {
        append_sealed_bytes(&mut turn_rt.sealed_thinking, seg, LIVE_STREAM_MAX_BYTES, false);
    }
    for seg in &turn_rt.live_text.segments {
        append_sealed_bytes(&mut turn_rt.sealed_text, seg, LIVE_STREAM_MAX_BYTES, false);
    }
    turn_rt.live_thinking.clear();
    turn_rt.live_text.clear();
}

fn find_sealed_key(sealed_map: &HashMap<String, SealedSegment>, final_id: &str) -> Option<String> {
    if sealed_map.contains_key(final_id) {
        return Some(final_id.to_string());
    }
    // Prefer non-empty live ids before falling back to an empty-id key (e.g. missing gateway message.id).
    if let Some(k) = sealed_map
        .keys()
        .find(|k| !k.is_empty() && live_id_matches(k, final_id))
    {
        return Some(k.clone());
    }
    if sealed_map.contains_key("") && live_id_matches("", final_id) {
        return Some(String::new());
    }
    None
}

fn strip_whitespace_insensitive_prefix<'a>(full: &'a str, prefix: &str) -> Option<&'a str> {
    let mut full_chars = full.char_indices().filter(|(_, c)| !c.is_whitespace());
    let mut matched_any = false;
    let mut last_end = 0usize;
    for pc in prefix.chars().filter(|c| !c.is_whitespace()) {
        let (idx, fc) = full_chars.next()?;
        if fc != pc {
            return None;
        }
        last_end = idx + fc.len_utf8();
        matched_any = true;
    }
    matched_any.then_some(&full[last_end..])
}

pub(super) fn reconcile_sealed_segment(
    sealed_map: &mut HashMap<String, SealedSegment>,
    final_id: &str,
    text: String,
    whitespace_flexible: bool,
) -> ReconcileOutcome {
    let Some(key) = find_sealed_key(sealed_map, final_id) else {
        return ReconcileOutcome::Unsealed(text);
    };
    let Some(sealed) = sealed_map.remove(&key) else {
        return ReconcileOutcome::Unsealed(text);
    };

    // Rule 1: Always attempt exact prefix strip first (even when `truncated` was set by sibling-segment eviction).
    if let Some(rest) = text.strip_prefix(&sealed.text) {
        return if rest.trim().is_empty() {
            ReconcileOutcome::Deduplicated
        } else {
            ReconcileOutcome::Remainder(rest.to_string())
        };
    }

    // Rule 2: Exact trimmed equality when untruncated.
    if !sealed.truncated && text.trim() == sealed.text.trim() {
        return ReconcileOutcome::Deduplicated;
    }

    // Rule 3: Multi-block suffixed exact continuation (`key != final_id` and non-empty key, e.g. `<msg_id>:1`, `<msg_id>:2`).
    // Never re-insert an empty key `""` so missing-id gateways can never pollute subsequent messages.
    if !sealed.truncated && !key.is_empty() && key != final_id {
        if let Some(remaining_sealed) = sealed.text.strip_prefix(&text) {
            if !remaining_sealed.trim().is_empty() {
                sealed_map.insert(
                    key,
                    SealedSegment {
                        text: remaining_sealed.to_string(),
                        truncated: false,
                        seal_count: sealed.seal_count,
                    },
                );
            }
            return ReconcileOutcome::Deduplicated;
        }
    }

    // Rule 4: Thinking-only whitespace-insensitive prefix & superset dedup (NEVER enabled for AssistantText).
    if whitespace_flexible {
        if let Some(rest) = strip_whitespace_insensitive_prefix(&text, &sealed.text) {
            let trimmed = rest.trim_start_matches(['\r', '\n']);
            return if trimmed.trim().is_empty() {
                ReconcileOutcome::Deduplicated
            } else {
                ReconcileOutcome::Remainder(trimmed.to_string())
            };
        }
        // Superset dedup: reasoning streams that emit both summary deltas and raw text deltas
        // under the same itemId while the finalized Thinking event retains only the summary.
        if strip_whitespace_insensitive_prefix(&sealed.text, &text).is_some() {
            return ReconcileOutcome::Deduplicated;
        }
        let sealed_norm: String = sealed.text.chars().filter(|c| !c.is_whitespace()).collect();
        let final_norm: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if !final_norm.is_empty() && sealed_norm.ends_with(&final_norm) {
            return ReconcileOutcome::Deduplicated;
        }
    }

    // Rule 5: Truncated bounded continuous tail-anchor match via `rfind` (never `find`).
    if sealed.truncated {
        if let Some(pos) = text.rfind(&sealed.text) {
            let rest = &text[pos + sealed.text.len()..];
            return if rest.trim().is_empty() {
                ReconcileOutcome::Deduplicated
            } else {
                ReconcileOutcome::Remainder(rest.to_string())
            };
        }
    }

    // Rule 6: Safe fallback — keep unknown content (including adapter-trimmed leading whitespace);
    // `key` (including `""`) has already been removed.
    ReconcileOutcome::Remainder(text)
}

/// Activity-only `session.updated` broadcasts go out at most this often per session
const ACTIVITY_PUSH_MS: i64 = 5000;

/// True for async metadata-only `ToolCall` re-emissions that attach `_yiTaskId` to an already-started subagent call.
fn is_subagent_bind_tool_call(input: &Value) -> bool {
    input.as_object().is_some_and(|o| o.contains_key("_yiTaskId"))
}

/// True for structured `System` notices reporting a transient mid-turn stream retry that abandons in-flight deltas.
pub(super) fn is_retry_system_notice(detail: Option<&ErrorDetail>) -> bool {
    let Some(key) = detail.map(|d| d.key.as_str()) else {
        return false;
    };
    matches!(key, "session.retrying" | "session.retryingGeneric")
        || key.ends_with(".apiRetry")
        || key.ends_with(".apiRetryStatus")
        || key.ends_with(".apiRetryWait")
        || key.ends_with(".apiRetryStatusWait")
        || key.ends_with(".safeguardRetry")
}

/// Atomic commit metadata returned by `Hub::emit_user_message` for `AfterCommit` rollback.
#[derive(Default)]
pub(super) struct EmitUserCommit {
    pub seq: i64,
    pub prev_turn: Option<TurnInfo>,
    pub started_new_turn: bool,
    pub prev_user_taken_over: bool,
    pub user_taken_over_changed: bool,
}

/// Handle adapters use to report events to the hub
#[derive(Clone)]
pub struct Emitter {
    pub(super) hub: Arc<Hub>,
    pub(super) sid: String,
    pub(super) gen: u64,
}

impl Emitter {
    pub(crate) fn sync_native_plan_dir(&self, config_dir: &Path) -> bool {
        self.hub.sync_native_plan_dir(&self.sid, self.gen, config_dir)
    }

    /// A yi_browser tool may run without asking: the browser is on and not paused (ACP permission requests)
    pub fn browser_tool_allowed(&self, name: &str) -> bool {
        self.hub.browsers.authorizes(&self.sid, name)
    }

    /// A yi_memory tool may run without CLI prompts; the gateway enforces plan mode, write policy and bot read-only
    pub fn memory_tool_allowed(&self, name: &str) -> bool {
        self.hub.memories.authorizes(&self.sid, name)
    }

    /// A yi_session tool may run without CLI prompts; the gateway is strictly read-only and family-scoped
    pub fn session_tool_allowed(&self, name: &str) -> bool {
        self.hub.session_mcp.authorizes(&self.sid, name)
    }

    /// A yi_review tool may run without CLI prompts; the gateway is strictly read-only
    pub fn review_tool_allowed(&self, name: &str) -> bool {
        self.hub.review_mcp.authorizes(&self.sid, name)
    }

    /// A yi_console tool may run without CLI prompts; the gateway enforces 4-tier permissions & confirm cards
    pub fn console_tool_allowed(&self, name: &str) -> bool {
        self.hub.console_mcp.authorizes(&self.sid, name)
    }

    /// A yi_bot / yi_task / yi_mcp tool may run without CLI prompts; the Bot engine enforces TurnTrust & ActionPolicy
    pub fn bot_tool_allowed(&self, name: &str) -> bool {
        self.hub.bot_mcp.authorizes(&self.sid, name)
    }

    /// Build a fresh L0 memory snapshot for this session (used after ACP compaction or load fallback)
    pub fn memory_prompt_snapshot(&self) -> Option<String> {
        let info = self.hub.info(&self.sid).ok()?;
        let settings = self.hub.settings.read().unwrap().clone();
        let supports_mcp = self
            .hub
            .agents
            .resolve_session(&info, &settings)
            .is_some_and(|a| a.capabilities(&settings).mcp);
        if info.mode != SessionMode::Structured || !supports_mcp || !settings.memory.enabled {
            return None;
        }
        self.hub
            .memories
            .build_l0_prompt(Path::new(&info.cwd), &settings, info.bot.is_some())
    }

    pub fn desktop_tool_allowed(&self, name: &str) -> bool {
        self.hub.desktop.authorizes(&self.sid, name)
            || self.hub.browsers.authorizes(&self.sid, name)
            || self.hub.memories.authorizes(&self.sid, name)
            || self.hub.session_mcp.authorizes(&self.sid, name)
            || self.hub.review_mcp.authorizes(&self.sid, name)
            || self.hub.console_mcp.authorizes(&self.sid, name)
            || self.hub.bot_mcp.authorizes(&self.sid, name)
    }

    pub fn event(&self, body: EventBody) {
        let end = match &body {
            EventBody::TurnEnd { stop_reason, .. } => Some(stop_reason.clone()),
            _ => None,
        };
        let hit = match &body {
            EventBody::RateLimit { phase, resets_at, limit, .. } if phase == "hit" => Some((*resets_at, limit.clone())),
            _ => None,
        };
        self.hub.emit(&self.sid, self.gen, body);
        if let Some((resets_at, limit)) = hit {
            self.hub.limit_hit(&self.sid, self.gen, resets_at, limit);
        }
        if let Some(r) = end {
            self.hub.sync_worktree_branch_async(&self.sid);
            self.hub.after_turn(&self.sid, self.gen, r.as_deref());
        }
    }

    /// Slash commands reported by the tool
    pub fn commands(&self, list: Vec<SlashCommand>) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let (tool, cwd, info_account, acp_agent_id, info_snap) = {
            let i = rt.info.lock().unwrap();
            (i.tool, i.cwd.clone(), i.account_id.clone(), i.acp_agent_id.clone(), i.clone())
        };
        let settings = self.hub.settings.read().unwrap().clone();
        let uses_launched = self
            .hub
            .agents
            .resolve_session(&info_snap, &settings)
            .map(|a| a.model_policy().uses_launched_account_as_scope())
            .unwrap_or_else(|| !info_snap.agent_id().is_some_and(|id| id.is_custom_acp()));
        let eff_info_acc = info_snap
            .agent_id()
            .map(|aid| self.hub.agent_model_scope(&aid, info_account.as_deref()))
            .unwrap_or_else(|| self.hub.model_scope(tool, info_account.as_deref(), acp_agent_id.as_deref()));
        let agent_key = super::session_command_agent_key(&info_snap);
        let cache_key = {
            let mut proc = rt.proc.lock().unwrap();
            let launched = if uses_launched {
                proc.launched_account.clone()
            } else {
                eff_info_acc.clone()
            };
            let has_proc = proc.cmd.is_some();
            let report_acc = if has_proc {
                launched
            } else {
                launched.or_else(|| eff_info_acc.clone())
            };
            let key = super::command_cache_key(&agent_key, &cwd, report_acc.as_deref());
            if !has_proc || report_acc == eff_info_acc {
                proc.commands = list.clone();
                proc.commands_key = (!list.is_empty()).then(|| key.clone());
            }
            (!list.is_empty()).then_some((agent_key, key))
        };
        if let Some((agent_key, key)) = cache_key {
            let filtered = crate::skills::filter_cacheable_builtin_commands(&list);
            if !filtered.is_empty() {
                let _ = self.hub.store.save_tool_commands(
                    &agent_key,
                    &filtered,
                    crate::store::CommandCacheSource::Session,
                );
            }
            self.hub.tool_commands.lock().unwrap().insert(key, list);
        }
    }

    /// The tool changed its permission mode itself (e.g. Claude leaving plan after planning).
    /// Unrecognized modes are recorded as is and the UI shows the raw name, so it never disagrees with the tool's actual state
    pub fn permission_mode(&self, mode: &str) {
        let m = mode.to_string();
        if m.is_empty() {
            return;
        }
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.permission_mode.as_deref().unwrap_or("default") == m {
                return false;
            }
            i.permission_mode = Some(m);
            true
        });
    }

    pub fn status(&self, status: SessionStatus, message: Option<String>) {
        self.event(EventBody::Status { status, message, detail: None });
    }

    pub fn status_coded(&self, status: SessionStatus, detail: ErrorDetail, message: String) {
        self.event(EventBody::Status {
            status,
            message: Some(message),
            detail: Some(detail),
        });
    }

    pub fn external_id(&self, id: &str) {
        let id = id.to_string();
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.external_id.as_deref() == Some(id.as_str()) {
                return false;
            }
            i.external_id = Some(id);
            true
        });
    }

    pub fn model(&self, model: &str) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let models = self.hub.models_for(&rt);
        let m = model.to_string();
        self.hub.set_info(&self.sid, self.gen, |i| {
            let next_effort = self.hub.sanitize_effort_for_info(i, Some(m.as_str()), i.effort.clone(), &models);
            if i.model.as_deref() == Some(m.as_str()) && i.effort == next_effort {
                return false;
            }
            i.model = Some(m);
            i.effort = next_effort;
            true
        });
    }

    /// A switch to `expected` ended with the process on `model` (`expected` itself once confirmed, the previous model
    /// when rejected). Recorded only while the session still names `expected`: the hub records a pick before the
    /// adapter sees it, so another name is a newer pick on its way. Returns whether it was recorded
    pub fn model_replaced(&self, expected: &str, model: &str) -> bool {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return false;
        };
        let models = self.hub.models_for(&rt);
        let mut applied = false;
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.model.as_deref().unwrap_or("") != expected {
                return false;
            }
            applied = true;
            let next = Some(model.to_string()).filter(|m| !m.is_empty());
            let next_effort = self.hub.sanitize_effort_for_info(i, next.as_deref(), i.effort.clone(), &models);
            if i.model == next && i.effort == next_effort {
                return false;
            }
            i.model = next;
            i.effort = next_effort;
            true
        });
        applied
    }

    /// An effort change to `expected` failed and the process remained on `actual`.
    /// Recorded only while the session still names `expected`: a newer pick already in Hub is left untouched.
    pub fn effort_replaced(&self, expected: Option<&str>, actual: Option<&str>) -> bool {
        if self.hub.alive(&self.sid, self.gen).is_none() {
            return false;
        }
        let exp = expected.filter(|s| !s.is_empty());
        let next = actual.filter(|s| !s.is_empty()).map(str::to_string);
        let mut applied = false;
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.effort.as_deref().filter(|s| !s.is_empty()) != exp {
                return false;
            }
            applied = true;
            if i.effort == next {
                return false;
            }
            i.effort = next;
            true
        });
        applied
    }

    /// Models the tool reported
    pub fn models(&self, models: Vec<ModelOption>) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        // A process that outlives an account switch (it ends after its turn) still reports for the account it
        // started on: saved there, and kept off the session, which now belongs to another account
        // The account the launch environment was built from (`StartSpec.account_id`, `None` = the system login)
        let (tool, current, acp_agent_id, info_snap) = {
            let i = rt.info.lock().unwrap();
            (i.tool, i.account_id.clone(), i.acp_agent_id.clone(), i.clone())
        };
        let agent_id = info_snap.agent_id();
        let settings = self.hub.settings.read().unwrap().clone();
        let uses_launched = self
            .hub
            .agents
            .resolve_session(&info_snap, &settings)
            .map(|a| a.model_policy().uses_launched_account_as_scope())
            .unwrap_or_else(|| !agent_id.as_ref().is_some_and(|id| id.is_custom_acp()));
        let current_scope = if let Some(ref aid) = agent_id {
            self.hub.agent_model_scope(aid, current.as_deref())
        } else {
            self.hub.model_scope(tool, current.as_deref(), acp_agent_id.as_deref())
        };
        let launched = if uses_launched {
            rt.proc.lock().unwrap().launched_account.clone()
        } else {
            current_scope.clone()
        };
        let effective = if let Some(ref aid) = agent_id {
            if self.hub.remember_agent_models(aid, launched.as_deref(), &models) {
                models
            } else {
                self.hub.saved_models_for(aid, launched.as_deref()).unwrap_or(models)
            }
        } else if self.hub.remember_models_for(tool, launched.as_deref(), &models) {
            models
        } else {
            // An empty or truncated model list keeps the saved list in effect.
            self.hub.saved_models(tool, launched.as_deref()).unwrap_or(models)
        };
        rt.proc.lock().unwrap().models = SessionModels { account: launched.clone(), list: effective.clone() };
        if current_scope != launched {
            return;
        }
        self.hub.set_info(&self.sid, self.gen, |i| {
            let next_effort = self.hub.sanitize_effort_for_info(i, i.model.as_deref(), i.effort.clone(), &effective);
            if i.effort == next_effort {
                return false;
            }
            i.effort = next_effort;
            true
        });
    }

    /// Merge a reported session model list with previously cached per-model `efforts`.
    ///
    /// Used by `configOptions`-based ACP sessions whose `session/new` / `load` / `resume` payload only
    /// includes thinking-effort options for the currently active model: preserves cached `efforts` on
    /// inactive models, keeps `active_model`'s efforts authoritative, invokes any agent-specific
    /// `on_session_models_open` hook, and only sanitizes `i.effort` when `i.model == active_model`.
    pub fn merge_models_with_cached_efforts(
        &self,
        mut models: Vec<ModelOption>,
        active_model: Option<&str>,
        preserve_default_first: bool,
    ) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let info_snap = rt.info.lock().unwrap().clone();
        let agent_id = info_snap.agent_id();
        let settings = self.hub.settings.read().unwrap().clone();
        let agent = self.hub.agents.resolve_session(&info_snap, &settings);
        let uses_launched = agent
            .as_ref()
            .map(|a| a.model_policy().uses_launched_account_as_scope())
            .unwrap_or_else(|| !agent_id.as_ref().is_some_and(|id| id.is_custom_acp()));
        let current_scope = if let Some(ref aid) = agent_id {
            self.hub.agent_model_scope(aid, info_snap.account_id.as_deref())
        } else {
            self.hub.model_scope(
                info_snap.tool,
                info_snap.account_id.as_deref(),
                info_snap.acp_agent_id.as_deref(),
            )
        };
        let (launched, proc_prev) = {
            let proc = rt.proc.lock().unwrap();
            let scope = if uses_launched {
                proc.launched_account.clone()
            } else {
                current_scope.clone()
            };
            (scope, proc.models.list.clone())
        };
        let saved_prev = if let Some(ref aid) = agent_id {
            self.hub.saved_models_for(aid, launched.as_deref()).unwrap_or_default()
        } else {
            self.hub
                .saved_models(info_snap.tool, launched.as_deref())
                .unwrap_or_default()
        };
        if preserve_default_first {
            if let Some(default_id) = saved_prev.first().map(|m| m.id.as_str()) {
                if let Some(pos) = models.iter().position(|m| m.id == default_id) {
                    if pos > 0 {
                        let first = models.remove(pos);
                        models.insert(0, first);
                    }
                }
            }
        }
        for m in &mut models {
            if active_model == Some(m.id.as_str()) {
                // Preserve compatible cached default_effort when the live session response
                // reports efforts for the active model without a default_effort field.
                if m.default_effort.is_empty() && !m.efforts.is_empty() {
                    if let Some(prev) = proc_prev
                        .iter()
                        .chain(saved_prev.iter())
                        .find(|p| {
                            p.id == m.id
                                && !p.default_effort.is_empty()
                                && m.efforts.iter().any(|e| e == &p.default_effort)
                        })
                    {
                        m.default_effort = prev.default_effort.clone();
                    }
                }
                continue;
            }
            if !m.efforts.is_empty() {
                continue;
            }
            if let Some(prev) = proc_prev
                .iter()
                .chain(saved_prev.iter())
                .find(|p| p.id == m.id && !p.efforts.is_empty())
            {
                m.efforts = prev.efforts.clone();
                if m.default_effort.is_empty() {
                    m.default_effort = prev.default_effort.clone();
                }
            }
        }
        if let Some(ref aid) = agent_id {
            self.hub.remember_agent_models(aid, launched.as_deref(), &models);
        } else {
            self.hub
                .remember_models_for(info_snap.tool, launched.as_deref(), &models);
        }
        rt.proc.lock().unwrap().models = SessionModels {
            account: launched.clone(),
            list: models.clone(),
        };
        if models.len() > 1 {
            if let Some(agent) = agent.as_ref() {
                agent
                    .model_policy()
                    .on_session_models_open(&self.hub, &rt, &info_snap, &models);
            }
        }
        if current_scope != launched {
            return;
        }
        self.hub.set_info(&self.sid, self.gen, |i| {
            if active_model.is_none() || i.model.as_deref() != active_model {
                return false;
            }
            let next_effort =
                self.hub
                    .sanitize_effort_for_info(i, i.model.as_deref(), i.effort.clone(), &models);
            if i.effort == next_effort {
                return false;
            }
            i.effort = next_effort;
            true
        });
    }

    /// Persisted cumulative USD cost recorded on this session (used to seed cumulative `usage_update` watermarks on resume/load).
    pub fn session_cost_usd(&self) -> f64 {
        self.hub
            .alive(&self.sid, self.gen)
            .map(|rt| rt.info.lock().unwrap().usage.cost_usd)
            .unwrap_or(0.0)
    }

    /// Update the known `efforts` for a single model reported by a live ACP session (e.g. OpenCode
    /// answering `session/set_config_option` for `model` or emitting `config_option_update`), and
    /// sanitize the session's effort if that model is currently selected.
    pub fn model_efforts(&self, model_id: &str, efforts: Vec<String>) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let (tool, current, acp_agent_id, info_snap) = {
            let i = rt.info.lock().unwrap();
            (i.tool, i.account_id.clone(), i.acp_agent_id.clone(), i.clone())
        };
        let agent_id = info_snap.agent_id();
        let settings = self.hub.settings.read().unwrap().clone();
        let uses_launched = self
            .hub
            .agents
            .resolve_session(&info_snap, &settings)
            .map(|a| a.model_policy().uses_launched_account_as_scope())
            .unwrap_or_else(|| !agent_id.as_ref().is_some_and(|id| id.is_custom_acp()));
        let current_scope = if let Some(ref aid) = agent_id {
            self.hub.agent_model_scope(aid, current.as_deref())
        } else {
            self.hub.model_scope(tool, current.as_deref(), acp_agent_id.as_deref())
        };
        let launched = {
            let mut proc = rt.proc.lock().unwrap();
            if let Some(entry) = proc.models.list.iter_mut().find(|m| m.id == model_id) {
                entry.efforts = efforts.clone();
            }
            if uses_launched {
                proc.launched_account.clone()
            } else {
                current_scope.clone()
            }
        };
        if let Some(ref aid) = agent_id {
            self.hub
                .update_agent_model_efforts(aid, launched.as_deref(), model_id, &efforts);
        } else {
            self.hub
                .update_model_efforts(tool, launched.as_deref(), model_id, &efforts);
        }
        if current_scope != launched {
            return;
        }
        let models = self.hub.models_for(&rt);
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.model.as_deref() != Some(model_id) {
                return false;
            }
            let next_effort = self.hub.sanitize_effort_for_info(i, i.model.as_deref(), i.effort.clone(), &models);
            if i.effort == next_effort {
                return false;
            }
            i.effort = next_effort;
            true
        });
    }

    /// Cursor answered a `session/set_config_option`: its model and that model's full parameter list. This is the
    /// only source of the cache. The user's choices win over the reported values (they are queued to be sent);
    /// an answer for another model (a late one, after the user picked again) only fills the cache
    pub fn model_config_confirmed(&self, model: &str, options: Vec<ModelConfigOption>) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else { return };
        let Some(agent_id) = rt.info.lock().unwrap().agent_id() else { return };
        self.hub.save_config_for(&agent_id, model, &options);
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.model.as_deref().filter(|m| !m.is_empty()).map(base_model).is_some_and(|t| t != model) { return false; }
            // An old `model[k=v,…]` string: its values count as the user's, and the session keeps just the model
            let legacy = i.model.as_deref().map(legacy_params).unwrap_or_default();
            let merged: Vec<_> = options.into_iter().map(|mut o| {
                let mine = i.model_config_options.iter().find(|m| m.id == o.id).map(|m| m.current_value.clone()).filter(|v| !v.is_empty())
                    .or_else(|| legacy.iter().find(|(k, _)| *k == o.id || is_effort_alias(k) && o.category == "thought_level").map(|(_, v)| v.clone()));
                if let Some(mine) = mine.filter(|v| o.options.iter().any(|c| &c.value == v)) {
                    o.current_value = mine;
                }
                o
            }).collect();
            let legacy_name = i.model.as_deref().is_some_and(|m| m.contains('['));
            if i.model.is_some() && !legacy_name && i.model_config_options == merged && !i.model_config_pending { return false; }
            if i.model.as_deref().map_or(true, str::is_empty) || legacy_name { i.model = Some(model.into()); }
            i.model_config_options = merged;
            i.model_config_pending = false;
            true
        });
        self.hub.model_config_known_for(&agent_id, model, None);
    }

    /// Model switch was rejected: the session goes back to the model it is on, with the values reported for
    /// it (not merged with the session's, which were chosen for the rejected model).
    /// Only while the session still names `failed`: the hub records a pick before the adapter sees it, so another
    /// name is a newer pick on its way. Returns whether the session went back.
    pub fn model_config_restored(&self, failed: &str, model: &str, options: Vec<ModelConfigOption>) -> bool {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else { return false };
        let Some(agent_id) = rt.info.lock().unwrap().agent_id() else { return false };
        // No values reported (session/new may list only the model) is not "this model has no parameters": nothing
        // is cached, and the session shows what the cache already knows.
        let options = if options.is_empty() {
            self.hub.stored_config_for(&agent_id, model).unwrap_or_default()
        } else {
            self.hub.save_config_for(&agent_id, model, &options);
            options
        };
        let mut applied = false;
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.model.as_deref().map(base_model) != Some(failed) { return false; }
            applied = true;
            i.model = Some(model.to_string());
            i.model_config_options = options;
            i.model_config_pending = false;
            true
        });
        self.hub.model_config_known_for(&agent_id, model, None);
        applied
    }

    /// No parameters are coming (switch failed, or this Cursor has no parameterized picker)
    pub fn model_config_settled(&self) {
        self.hub.set_info(&self.sid, self.gen, |i| std::mem::take(&mut i.model_config_pending));
    }

    /// Cursor refused a parameter value: show the value it actually runs with
    pub fn model_config_value(&self, id: &str, value: &str) {
        self.hub.set_info(&self.sid, self.gen, |i| {
            let Some(o) = i.model_config_options.iter_mut().find(|o| o.id == id) else { return false };
            if o.current_value == value { return false; }
            o.current_value = value.into();
            true
        });
    }

    /// Context usage percentage
    pub fn context(&self, percent: f64) {
        let p = (percent.clamp(0.0, 100.0) * 10.0).round() / 10.0;
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.context_percent == Some(p) {
                return false;
            }
            i.context_percent = Some(p);
            true
        });
    }

    pub fn background_tasks(&self, tasks: Vec<BackgroundTask>) {
        let ended = tasks.is_empty();
        self.hub.set_info(&self.sid, self.gen, |i| {
            if i.background_tasks == tasks {
                return false;
            }
            i.background_tasks = tasks;
            true
        });
        if ended {
            self.hub.restart_when_settled(&self.sid, self.gen);
        }
    }

    /// Update in-memory metadata for a subagent tracked by this session (never persisted to SQLite).
    pub fn subagent_meta(&self, task_id: &str, f: impl FnOnce(&mut super::SubagentRecord)) {
        if task_id.is_empty() {
            return;
        }
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let mut map = rt.subagents.lock().unwrap();
        let rec = map.entry(task_id.to_string()).or_insert_with(|| super::SubagentRecord {
            task_id: task_id.to_string(),
            ..Default::default()
        });
        f(rec);
    }

    /// Append one structured event to a subagent's live read-only activity buffer (never touches SQLite).
    pub fn subagent_event(&self, task_id: &str, body: EventBody) {
        if task_id.is_empty() {
            return;
        }
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let ts = now_ms();
        let mut map = rt.subagents.lock().unwrap();
        let rec = map.entry(task_id.to_string()).or_insert_with(|| super::SubagentRecord {
            task_id: task_id.to_string(),
            ..Default::default()
        });
        if rec.started_at.is_none() {
            rec.started_at = Some(ts);
        }
        rec.push_event(ts, body);
    }

    /// Rekey or merge an earlier temporary subagent key (e.g. Claude `parent_tool_use_id`) into its canonical `task_id`
    /// and remember `old_id` as an alias for subsequent `session.taskEvents` lookups.
    pub fn subagent_alias(&self, old_id: &str, new_id: &str) {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return;
        }
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let mut map = rt.subagents.lock().unwrap();
        let old = map.remove(old_id);
        let dst = map.entry(new_id.to_string()).or_insert_with(|| super::SubagentRecord {
            task_id: new_id.to_string(),
            ..Default::default()
        });
        if !dst.aliases.iter().any(|a| a == old_id) {
            dst.aliases.push(old_id.to_string());
        }
        if let Some(old) = old {
            for a in old.aliases {
                if a != new_id && !dst.aliases.iter().any(|x| x == &a) {
                    dst.aliases.push(a);
                }
            }
            if dst.description.is_empty() {
                dst.description = old.description;
            }
            if dst.prompt.is_none() {
                dst.prompt = old.prompt;
            }
            if dst.status.is_empty() {
                dst.status = old.status;
            }
            if dst.started_at.is_none() {
                dst.started_at = old.started_at;
            }
            if dst.ended_at.is_none() {
                dst.ended_at = old.ended_at;
            }
            if dst.output_file.is_none() {
                dst.output_file = old.output_file;
            }
            if dst.source.is_none() {
                dst.source = old.source;
            }
            if let Some(n) = old.tool_uses {
                dst.tool_uses = Some(dst.tool_uses.unwrap_or(0).max(n));
            }
            if let Some(tok) = old.total_tokens {
                dst.total_tokens = Some(dst.total_tokens.unwrap_or(0).max(tok));
            }
            if !old.events.is_empty() {
                if dst.events.is_empty() {
                    dst.events = old.events;
                    dst.truncated = old.truncated;
                    dst.next_seq = old.next_seq;
                } else {
                    let mut merged = std::collections::VecDeque::with_capacity(
                        (old.events.len() + dst.events.len()).min(super::MAX_SUBAGENT_LIVE_EVENTS),
                    );
                    let mut truncated = old.truncated || dst.truncated;
                    let total = old.events.len() + dst.events.len();
                    let drop_n = total.saturating_sub(super::MAX_SUBAGENT_LIVE_EVENTS);
                    if drop_n > 0 {
                        truncated = true;
                    }
                    let mut seq = 0i64;
                    for mut ev in old.events.into_iter().chain(dst.events.drain(..)).skip(drop_n) {
                        seq += 1;
                        ev.seq = seq;
                        merged.push_back(ev);
                    }
                    dst.events = merged;
                    dst.truncated = truncated;
                    dst.next_seq = seq;
                }
            }
        }
    }

    /// Track whether an adapter watch (Antigravity's `AgyWatch`) is still active waiting for background task
    /// discovery or a reactive parent wakeup turn. Deferred restarts, idle release, and host-account switches wait
    /// until both `background_tasks` is empty and `watch_active` is false.
    pub fn watch_active(&self, active: bool) {
        let Some(rt) = self.hub.alive(&self.sid, self.gen) else {
            return;
        };
        let prev = rt.watch_active.swap(active, std::sync::atomic::Ordering::Relaxed);
        if prev && !active {
            self.hub.restart_when_settled(&self.sid, self.gen);
        }
    }

    /// Close a reopened Qoder wakeup atomically. A real user turn that opened (`begin_turn`, same info lock)
    /// owns the session: abort without a TurnEnd or `after_turn`, leaving the wake for that prompt to take over.
    /// Returns whether the closing TurnEnd was committed.
    pub fn end_wake_turn(&self) -> bool {
        let seq = self.hub.emit_inner(
            &self.sid,
            self.gen,
            EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
            true,
            true,
        );
        if seq == 0 {
            return false;
        }
        self.hub.sync_worktree_branch_async(&self.sid);
        self.hub.after_turn(&self.sid, self.gen, Some("end_turn"));
        true
    }

    pub fn title_if_empty(&self, title: &str) {
        let t = truncate(title, 80);
        let mut rename_wt = false;
        self.hub.set_info(&self.sid, self.gen, |i| {
            if !i.title.trim().is_empty() || t.trim().is_empty() {
                return false;
            }
            i.title = t.clone();
            rename_wt = i.worktree.as_ref().is_some_and(|w| w.temporary_branch);
            true
        });
        if rename_wt {
            self.hub.maybe_auto_rename_worktree(&self.sid, title);
        }
    }

    pub fn pty_output(&self, data: &[u8]) {
        self.hub.term_output(&self.sid, self.gen, data);
    }

    pub fn exited(&self, message: Option<String>) {
        self.hub.exited(&self.sid, self.gen, message, None);
    }

    pub fn exited_coded(&self, detail: ErrorDetail, message: String) {
        self.hub.exited(&self.sid, self.gen, Some(message), Some(detail));
    }

    /// Record the events produced while cleaning up a process that is exiting.
    pub(crate) fn exit_cleanup_event(&self, body: EventBody) {
        self.hub.emit_inner(&self.sid, self.gen, body, false, false);
    }

    /// Pids in the process tree of a terminal-mode run (for matching Kiro's .lock files)
    pub fn tool_pids(&self, pids: Vec<u32>) {
        self.hub.note_pids(&self.sid, self.gen, pids);
    }

    pub fn session_id(&self) -> &str {
        &self.sid
    }

    /// Notify hub that resuming an account's native tool session failed and fell back to a fresh thread/session
    pub fn resume_fallback(&self) {
        self.hub.resume_fallback(&self.sid, self.gen);
    }

    pub fn fork_fallback(&self, handoff: Option<String>) {
        self.hub.fork_fallback(&self.sid, self.gen, handoff);
    }

    /// Context put before the next delivered message, replacing any pending hand-off (Cursor's emulated /compact
    /// hands its summary to the fresh tool session this way). Kept by the hub, so it survives an adapter restart
    pub fn pending_context(&self, text: String) {
        if let Some(rt) = self.hub.alive(&self.sid, self.gen) {
            rt.turn.lock().unwrap().pending_handoff = Some(text);
        }
    }
}

impl Hub {
    /// Broadcast a turn activity change, at most once per `ACTIVITY_PUSH_MS` per session. A change inside the window
    /// schedules one trailing broadcast, so the latest activity (often a long command) still shows up
    pub(super) fn push_activity(&self, rt: &Arc<SessionRt>, ts: i64) {
        let wait = {
            let mut p = rt.activity_push.lock().unwrap();
            if ts - p.0 >= ACTIVITY_PUSH_MS {
                p.0 = ts;
                None
            } else if p.1 {
                return;
            } else {
                p.1 = true;
                Some(ACTIVITY_PUSH_MS - (ts - p.0))
            }
        };
        let Some(wait) = wait else {
            let _persist = rt.persist_lock.lock().unwrap();
            if rt.deleted.load(Ordering::Acquire) {
                return;
            }
            let info = rt.info.lock().unwrap().clone();
            self.broadcast_updated(&info);
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            rt.activity_push.lock().unwrap().1 = false;
            return;
        };
        let (bus, rt) = (self.bus.clone(), rt.clone());
        handle.spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait.max(0) as u64)).await;
            {
                let mut p = rt.activity_push.lock().unwrap();
                p.1 = false;
                p.0 = now_ms();
            }
            let _persist = rt.persist_lock.lock().unwrap();
            // Do not resurrect or emit for a deleted session even if extra Arc refs remain
            if rt.deleted.load(Ordering::Acquire) {
                return;
            }
            let info = rt.info.lock().unwrap().clone();
            let _ = bus.send(Arc::new(Outbound {
                session_id: None,
                method: methods::EV_SESSION_UPDATED,
                params: serde_json::to_value(&info).unwrap_or(Value::Null),
            }));
        });
    }

    /// Number, update session state, persist, broadcast. gen=0 means emitted by the hub itself (generation not checked)
    pub fn emit(&self, sid: &str, gen: u64, body: EventBody) {
        let _ = self.emit_inner(sid, gen, body, true, false);
    }

    #[cfg(test)]
    pub(super) fn emit_returning_seq(&self, sid: &str, gen: u64, body: EventBody) -> i64 {
        self.emit_inner(sid, gen, body, true, false)
    }

    pub(super) fn emit_user_message(
        &self,
        sid: &str,
        text: String,
        images: Vec<ImageRef>,
        origin: Option<String>,
        human_takeover: bool,
    ) -> EmitUserCommit {
        self.emit_inner_impl(
            sid,
            0,
            EventBody::UserMessage { text, images, origin },
            true,
            false,
            true,
            human_takeover,
        )
    }

    #[cfg(test)]
    pub(crate) fn test_emit_user_message(
        &self,
        sid: &str,
        text: String,
        origin: Option<String>,
        human_takeover: bool,
    ) {
        let _ = self.emit_user_message(sid, text, vec![], origin, human_takeover);
    }

    /// Atomically seal any in-flight live thinking/text segments to SQLite before persisting a new
    /// mid-turn `UserMessage`, keeping event seqs and timestamps causally ordered.
    /// Caller MUST hold `rt.persist_lock`. Returns `false` if any seal write fails so the caller
    /// aborts `UserMessage` emission instead of persisting out-of-order events.
    fn seal_live_segments_before_user_locked(&self, sid: &str, rt: &SessionRt, now: i64) -> bool {
        let mut non_empty: Vec<(bool, LiveStreamSegment)> = {
            let mut turn_guard = rt.turn.lock().unwrap();
            if turn_guard.live_thinking.is_empty() && turn_guard.live_text.is_empty() {
                return true;
            }
            let mut list = Vec::new();
            for seg in &turn_guard.live_thinking.segments {
                if !seg.text.trim().is_empty() {
                    list.push((false, seg.clone()));
                }
            }
            for seg in &turn_guard.live_text.segments {
                if !seg.text.trim().is_empty() {
                    list.push((true, seg.clone()));
                }
            }
            if list.is_empty() {
                record_remaining_live_whitespace_and_clear(&mut turn_guard);
                return true;
            }
            list
        };

        non_empty.sort_by_key(|(is_text, seg)| (seg.after_seq, seg.started_at, *is_text));

        for (is_text, seg) in non_empty {
            let sealed_id = {
                let turn_rt = rt.turn.lock().unwrap();
                let sealed_map = if is_text {
                    &turn_rt.sealed_text
                } else {
                    &turn_rt.sealed_thinking
                };
                let next_count = sealed_map.get(&seg.id).map_or(1, |s| s.seal_count + 1);
                format!("{}:seal{}", seg.id, next_count)
            };
            let floor = rt.last_event_ts.load(Ordering::Acquire);
            let sealed_ts = seg.started_at.max(floor).min(now);
            let body = if is_text {
                EventBody::AssistantText {
                    id: sealed_id,
                    text: seg.text.clone(),
                }
            } else {
                EventBody::Thinking {
                    id: sealed_id,
                    text: seg.text.clone(),
                }
            };
            let (prev_info, ev) = {
                let mut info = rt.info.lock().unwrap();
                let prev_info = info.clone();
                info.last_seq += 1;
                info.updated_at = info.updated_at.max(sealed_ts);
                let ev = Event {
                    seq: info.last_seq,
                    ts: sealed_ts,
                    body,
                };
                (prev_info, ev)
            };
            if let Err(e) = self.store.append_event(sid, &ev) {
                crate::warn!("failed to persist sealed live segment for session {sid}: {e}");
                *rt.info.lock().unwrap() = prev_info;
                return false;
            }
            rt.note_persisted_event(ev.seq, ev.ts);
            {
                let mut turn_rt = rt.turn.lock().unwrap();
                if is_text {
                    turn_rt.last_text = seg.text.clone();
                    append_sealed_bytes(&mut turn_rt.sealed_text, &seg, LIVE_STREAM_MAX_BYTES, true);
                    turn_rt.live_text.remove_exact(&seg.id);
                } else {
                    append_sealed_bytes(&mut turn_rt.sealed_thinking, &seg, LIVE_STREAM_MAX_BYTES, true);
                    turn_rt.live_thinking.remove_exact(&seg.id);
                }
            }
            self.publish(
                Some(sid.to_string()),
                methods::EV_SESSION_EVENT,
                json!({ "sessionId": sid, "event": ev }),
            );
        }

        {
            let mut turn_guard = rt.turn.lock().unwrap();
            record_remaining_live_whitespace_and_clear(&mut turn_guard);
        }
        true
    }

    pub(super) fn emit_inner(&self, sid: &str, gen: u64, body: EventBody, update_activity_time: bool, wake: bool) -> i64 {
        self.emit_inner_impl(sid, gen, body, update_activity_time, wake, false, false).seq
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inner_impl(
        &self,
        sid: &str,
        gen: u64,
        mut body: EventBody,
        mut update_activity_time: bool,
        wake: bool,
        start_turn: bool,
        human_takeover: bool,
    ) -> EmitUserCommit {
        let Some(rt) = self.alive(sid, gen) else {
            return EmitUserCommit::default();
        };
        if body.is_ephemeral() {
            let _persist = rt.persist_lock.lock().unwrap();
            if self.alive(sid, gen).is_none() {
                return EmitUserCommit::default();
            }
            let ts = now_ms();
            match &mut body {
                EventBody::AssistantDelta { id, delta, delta_seq, after_seq } if !delta.is_empty() => {
                    let cur_seq = rt.last_seq.load(Ordering::Acquire);
                    let mut turn_rt = rt.turn.lock().unwrap();
                    // Starting a new streaming segment id supersedes any unclosed earlier segment (e.g. aborted stream retry).
                    turn_rt.live_text.clear_other_ids(id);
                    let (seq, seg_after_seq) =
                        turn_rt.live_text.push(id, delta, ts, cur_seq, LIVE_STREAM_MAX_BYTES);
                    *delta_seq = Some(seq);
                    *after_seq = Some(seg_after_seq);
                }
                EventBody::ThinkingDelta { id, delta, delta_seq, after_seq } if !delta.is_empty() => {
                    let cur_seq = rt.last_seq.load(Ordering::Acquire);
                    let mut turn_rt = rt.turn.lock().unwrap();
                    turn_rt.live_thinking.clear_other_ids(id);
                    let (seq, seg_after_seq) =
                        turn_rt.live_thinking.push(id, delta, ts, cur_seq, LIVE_STREAM_MAX_BYTES);
                    *delta_seq = Some(seq);
                    *after_seq = Some(seg_after_seq);
                }
                _ => {}
            }
            self.publish(
                Some(sid.to_string()),
                methods::EV_SESSION_EVENT,
                json!({ "sessionId": sid, "event": Event { seq: 0, ts, body } }),
            );
            return EmitUserCommit::default();
        }
        if let EventBody::TurnEnd { model, .. } = &mut body {
            if model.is_none() {
                *model = rt.info.lock().unwrap().model.clone().filter(|m| !m.is_empty());
            }
        }

        let kind_turn_end = matches!(body, EventBody::TurnEnd { .. });
        let _delivery = kind_turn_end.then(|| rt.delivery_lock.lock().unwrap());
        let Some(rt) = self.alive(sid, gen) else {
            return EmitUserCommit::default();
        };
        // Check wake TurnEnd guard BEFORE consuming active_checkpoint so an active user turn never loses its checkpoint.
        if wake && kind_turn_end && rt.info.lock().unwrap().turn.as_ref().is_some_and(|t| t.ended_at.is_none()) {
            return EmitUserCommit::default();
        }
        let finalize_ckpt = kind_turn_end
            || matches!(
                body,
                EventBody::Interrupted { .. }
                    | EventBody::Status {
                        status: SessionStatus::Exited | SessionStatus::Error,
                        ..
                    }
            );
        let prepared_ckpt = if finalize_ckpt {
            // Take under a separate binding so `rt.turn` drops before `prepare_turn_checkpoint` locks `turn_files`.
            let active = rt.turn.lock().unwrap().active_checkpoint.take();
            active.and_then(|a| self.prepare_turn_checkpoint(&rt, a))
        } else {
            None
        };

        let mut notify: Option<(String, Option<ErrorDetail>, String, Option<ErrorDetail>)> = None;
        let mut limit_notice: Option<Value> = None;
        // Only the turn's activity changed: broadcast (throttled) without saving
        let mut activity = false;
        let mut trimmed_refs = Vec::new();
        let _persist = rt.persist_lock.lock().unwrap();
        if self.alive(sid, gen).is_none() {
            drop(_persist);
            drop(_delivery);
            if let Some(ckpt) = prepared_ckpt {
                run_off_tokio_worker(|| {
                    crate::gitops::delete_refs(&ckpt.cwd, &[ckpt.base_ref, ckpt.end_ref]);
                });
            }
            return EmitUserCommit::default();
        }
        let ts = now_ms();
        if start_turn && matches!(&body, EventBody::UserMessage { .. }) {
            if !self.seal_live_segments_before_user_locked(sid, &rt, ts) {
                drop(_persist);
                drop(_delivery);
                return EmitUserCommit::default();
            }
        }
        match &mut body {
            EventBody::AssistantText { id, text } => {
                let mut turn_rt = rt.turn.lock().unwrap();
                let raw = std::mem::take(text);
                match reconcile_sealed_segment(&mut turn_rt.sealed_text, id, raw, false) {
                    ReconcileOutcome::Unsealed(out) | ReconcileOutcome::Remainder(out) => {
                        *text = out;
                    }
                    ReconcileOutcome::Deduplicated => {
                        // Only remove the matching live text segment; never clear `live_thinking`
                        // because pre-steer thinking was already sealed and current live thinking is post-steer.
                        turn_rt.live_text.remove_matching(id);
                        drop(turn_rt);
                        drop(_persist);
                        drop(_delivery);
                        return EmitUserCommit::default();
                    }
                }
            }
            EventBody::Thinking { id, text } => {
                let mut turn_rt = rt.turn.lock().unwrap();
                let raw = std::mem::take(text);
                match reconcile_sealed_segment(&mut turn_rt.sealed_thinking, id, raw, true) {
                    ReconcileOutcome::Unsealed(out) | ReconcileOutcome::Remainder(out) => {
                        *text = out;
                    }
                    ReconcileOutcome::Deduplicated => {
                        turn_rt.live_thinking.remove_matching(id);
                        drop(turn_rt);
                        drop(_persist);
                        drop(_delivery);
                        return EmitUserCommit::default();
                    }
                }
            }
            _ => {}
        }
        let (prev_info, prev_turn, started_new_turn, prev_user_taken_over, user_taken_over_changed, ev, info, changed) = {
            let mut info = rt.info.lock().unwrap();
            let prev_info = info.clone();
            let prev_turn = prev_info.turn.clone();
            let prev_user_taken_over = prev_info.user_taken_over;
            let started_new_turn = if start_turn {
                // A turn starts with a message delivered to the tool (history imported on a mode switch starts none);
                // persisted under the same `persist_lock` as UserMessage so append_event failure rolls back atomically.
                begin_turn(&rt, &mut info, ts)
            } else {
                false
            };
            let mut changed = started_new_turn;
            let mut user_taken_over_changed = false;
            if start_turn {
                if human_takeover {
                    if info.is_ai_dispatched_source() && !info.user_taken_over {
                        info.user_taken_over = true;
                        user_taken_over_changed = true;
                        changed = true;
                    }
                } else if info.bot.as_ref().is_some_and(|b| b.role == "task")
                    && matches!(&body, EventBody::UserMessage { origin: Some(o), .. } if o == "bot-engine")
                    && info.user_taken_over
                {
                    info.user_taken_over = false;
                    user_taken_over_changed = true;
                    changed = true;
                }
            }
            match &body {
                EventBody::Status { status, .. } => {
                    if info.status != *status {
                        info.status = *status;
                        changed = true;
                    }
                    // The process is gone: so is the turn it was running (the next message starts a new one)
                    if matches!(status, SessionStatus::Exited | SessionStatus::Error) {
                        rt.turn.lock().unwrap().active_schedule_id = None;
                        update_activity_time = false;
                        if *status == SessionStatus::Error {
                            info.last_process_error_at = Some(ts);
                            changed = true;
                        }
                        if let Some(t) = info.turn.as_mut().filter(|t| t.activity.is_some() || t.ended_at.is_none()) {
                            t.activity = None;
                            t.ended_at.get_or_insert(ts);
                            changed = true;
                        }
                    }
                }
                EventBody::PermissionRequest {
                    request_id, tool_name, title, title_detail, input, options, questions,
                } => {
                    {
                        let mut turn_rt = rt.turn.lock().unwrap();
                        turn_rt.pending_briefs.retain(|x| x.request_id != *request_id);
                        turn_rt.pending_briefs.push(pending_brief(
                            request_id,
                            tool_name,
                            title,
                            title_detail.clone(),
                            input,
                            options,
                            !questions.is_empty(),
                            ts,
                        ));
                        info.pending = turn_rt.pending_briefs.first().cloned();
                        turn_rt.pending.insert(request_id.clone());
                        info.pending_permissions = turn_rt.pending.len() as u32;
                    }
                    info.status = SessionStatus::WaitingPermission;
                    changed = true;
                    let name = self.display_name(&info);
                    notify = Some(if questions.is_empty() {
                        (
                            format!("{name} awaiting approval"),
                            Some(ErrorDetail::new("notify.awaitingApproval").param("name", name)),
                            title.clone(),
                            title_detail.clone(),
                        )
                    } else {
                        (
                            format!("{name} is waiting for your answer"),
                            Some(ErrorDetail::new("notify.waitingAnswer").param("name", name)),
                            questions[0].question.clone(),
                            None,
                        )
                    });
                }
                EventBody::PermissionResolved { request_id, option_id, .. } => {
                    {
                        let mut turn_rt = rt.turn.lock().unwrap();
                        // A reject option chosen (cancellations on interrupt and skipped questions don't count)
                        let rejected = turn_rt
                            .pending_briefs
                            .iter()
                            .find(|x| x.request_id == *request_id)
                            .filter(|x| x.options.iter().any(|o| o.id == *option_id && o.kind.starts_with("reject")));
                        if let (Some(x), Some(t)) = (rejected, info.turn.as_mut().filter(|t| t.ended_at.is_none())) {
                            t.rejected = Some(x.detail.clone().unwrap_or_else(|| x.title.clone()));
                        }
                        turn_rt.pending_briefs.retain(|x| x.request_id != *request_id);
                        info.pending = turn_rt.pending_briefs.first().cloned();
                        turn_rt.pending.remove(request_id);
                        info.pending_permissions = turn_rt.pending.len() as u32;
                        if turn_rt.pending.is_empty() && info.status == SessionStatus::WaitingPermission {
                            info.status = SessionStatus::Running;
                        }
                    }
                    changed = true;
                }
                EventBody::Usage { usage } => {
                    info.usage.add(usage);
                    let proj_cwd = info
                        .worktree
                        .as_ref()
                        .map(|w| w.repo_root.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(info.cwd.as_str());
                    let model = info.model.as_deref().unwrap_or("");
                    let ext_id = info.external_id.as_deref().unwrap_or("");
                    let settings = self.settings.read().unwrap().clone();
                    let usage_tool = self
                        .agents
                        .resolve_session(&info, &settings)
                        .map(|a| a.usage_bucket_key())
                        .unwrap_or_else(|| info.session_kind_str());
                    let _ = self
                        .store
                        .log_usage(sid, &usage_tool, ts, usage, proj_cwd, model, ext_id);
                    changed = true;
                }
                EventBody::UserMessage { text, origin, .. } => {
                    if info.title.trim().is_empty() {
                        let fallback_line = if origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                            crate::scheduler::parse_schedule_envelope(text)
                                .map(|env| {
                                    if !env.name.trim().is_empty() {
                                        env.name
                                    } else {
                                        env.body.lines().next().unwrap_or("").to_string()
                                    }
                                })
                                .unwrap_or_default()
                        } else {
                            text.lines().next().unwrap_or("").to_string()
                        };
                        info.title = truncate(&fallback_line, 80);
                        if !info.title.trim().is_empty() {
                            info.title_auto = true;
                        }
                        rt.title_auto.store(true, Ordering::Release);
                    }
                    if info.status == SessionStatus::Idle
                        || (start_turn && info.status == SessionStatus::Starting)
                    {
                        info.status = SessionStatus::Running;
                    }
                    changed = true;
                }
                // Only inside a turn that `deliver` started: imported history goes through here too
                EventBody::ToolCall { name, title, diffs, .. } if info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()) => {
                    let t = info.turn.as_mut().unwrap();
                    let files_len = {
                        let mut turn_rt = rt.turn.lock().unwrap();
                        turn_rt.turn_files.extend(diffs.iter().filter(|d| !d.path.is_empty()).map(|d| d.path.clone()));
                        turn_rt.turn_files.len() as u32
                    };
                    t.files_changed = files_len;
                    t.activity = Some(TurnActivity { name: name.clone(), title: one_line(title, 160), at: ts });
                    activity = true;
                }
                EventBody::AssistantText { text, .. } => {
                    if !text.trim().is_empty() {
                        rt.turn.lock().unwrap().last_text = text.clone();
                    }
                }
                // Doesn't block the turn, so no pending or status change; only tell the user someone is waiting
                EventBody::AsyncQuestion { questions, .. } if info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()) => {
                    if let Some(q) = questions.first() {
                        let name = self.display_name(&info);
                        notify = Some((
                            format!("{name} is waiting for your answer"),
                            Some(ErrorDetail::new("notify.waitingAnswer").param("name", name)),
                            q.question.clone(),
                            None,
                        ));
                    }
                }
                EventBody::TurnEnd { stop_reason, .. } => {
                    // A synthetic wakeup TurnEnd must not end a real user turn: begin_turn holds this same lock,
                    // so checking here serializes the wake's settle with a prompt opening a turn (no check-then-emit gap)
                    if wake && info.turn.as_ref().is_some_and(|t| t.ended_at.is_none()) {
                        return EmitUserCommit::default();
                    }
                    let (reply, is_limited, failover_pending, limit_probing) = {
                        let turn_rt = rt.turn.lock().unwrap();
                        (
                            turn_rt.last_text.clone(),
                            turn_rt.limited,
                            turn_rt.pending_failover.is_some(),
                            turn_rt.limit_probing,
                        )
                    };
                    if !matches!(info.status, SessionStatus::Exited | SessionStatus::Error) {
                        info.status = SessionStatus::Idle;
                    }
                    if let Some(t) = &mut info.turn {
                        t.ended_at.get_or_insert(ts);
                        t.activity = None;
                    }
                    changed = true;
                    if !info.suppresses_completion_notice() {
                        let (what, key_plain, key_titled) = match stop_reason.as_deref() {
                            Some("error" | "failed") => ("failed", "notify.turnError", "notify.turnErrorTitled"),
                            Some("interrupted" | "cancelled") => ("interrupted", "notify.turnInterrupted", "notify.turnInterruptedTitled"),
                            _ => ("replied", "notify.turnDone", "notify.turnDoneTitled"),
                        };
                        let name = self.display_name(&info);
                        let (title, title_detail) = if info.title.trim().is_empty() {
                            (
                                format!("{name} {what}"),
                                ErrorDetail::new(key_plain).param("name", name.clone()),
                            )
                        } else {
                            let topic = snippet(&info.title, 60);
                            (
                                format!("{name} {what}: {topic}"),
                                ErrorDetail::new(key_titled).param("name", name.clone()).param("title", topic),
                            )
                        };
                        if is_limited {
                            if !failover_pending {
                                // The client builds the text in its own language from these fields
                                let at = info.auto_resume.as_ref().map(|a| a.at);
                                let probing = limit_probing && self.settings.read().unwrap().auto_resume.unwrap_or(true);
                                notify = Some((
                                    format!("{name} usage limit reached"),
                                    Some(ErrorDetail::new("notify.usageLimitReached").param("name", name.clone())),
                                    if at.is_some() || probing {
                                        "Will continue automatically after reset".into()
                                    } else {
                                        "Will not continue automatically".into()
                                    },
                                    Some(ErrorDetail::new(if at.is_some() || probing {
                                        "notify.usageLimitAutoContinue"
                                    } else {
                                        "notify.usageLimitNoAutoContinue"
                                    })),
                                ));
                                limit_notice = Some(json!({ "name": name, "tool": info.tool, "resumeAt": at, "probing": probing }));
                            }
                        } else {
                            notify = Some((title, Some(title_detail), snippet(&reply, 240), None));
                        }
                    }
                }
                EventBody::Rewound { .. } => {
                    changed = true;
                }
                EventBody::AccountSwitched { .. } => {
                    update_activity_time = false;
                }
                _ => {}
            }
            info.last_seq += 1;
            if update_activity_time {
                info.updated_at = info.updated_at.max(ts);
            }
            if let Some(ref ckpt) = prepared_ckpt {
                let turn_end_seq = info.last_seq;
                info.checkpoints.push(yi_proto::TurnCheckpoint {
                    turn: ckpt.turn,
                    user_seq: ckpt.user_seq,
                    turn_end_seq: Some(turn_end_seq),
                    base_ref: ckpt.base_ref.clone(),
                    end_ref: Some(ckpt.end_ref.clone()),
                    files_changed: ckpt.files_changed,
                    added: ckpt.added,
                    deleted: ckpt.deleted,
                    paths: ckpt.paths.clone(),
                });
                const MAX_CHECKPOINTS: usize = 200;
                if info.checkpoints.len() > MAX_CHECKPOINTS {
                    let drop_n = info.checkpoints.len() - MAX_CHECKPOINTS;
                    for old in info.checkpoints.drain(0..drop_n) {
                        trimmed_refs.push(old.base_ref);
                        if let Some(er) = old.end_ref {
                            trimmed_refs.push(er);
                        }
                    }
                }
                changed = true;
            }
            let ev = Event {
                seq: info.last_seq,
                ts,
                body,
            };
            (
                prev_info,
                prev_turn,
                started_new_turn,
                prev_user_taken_over,
                user_taken_over_changed,
                ev,
                info.clone(),
                changed,
            )
        };

        if let Err(e) = self.store.append_event(sid, &ev) {
            crate::warn!("failed to persist event for session {sid}: {e}");
            *rt.info.lock().unwrap() = prev_info;
            drop(_persist);
            drop(_delivery);
            if let Some(ckpt) = prepared_ckpt {
                run_off_tokio_worker(|| {
                    crate::gitops::delete_refs(&ckpt.cwd, &[ckpt.base_ref, ckpt.end_ref]);
                });
            }
            return EmitUserCommit::default();
        }
        rt.note_persisted_event(ev.seq, ev.ts);
        {
            let needs_turn_update = prepared_ckpt.is_some()
                || matches!(
                    &ev.body,
                    EventBody::UserMessage { .. }
                        | EventBody::Thinking { .. }
                        | EventBody::AssistantText { .. }
                        | EventBody::ToolCall { .. }
                        | EventBody::Error { .. }
                        | EventBody::TurnEnd { .. }
                        | EventBody::Cleared {}
                        | EventBody::Rewound { .. }
                        | EventBody::Interrupted { .. }
                        | EventBody::Status {
                            status: SessionStatus::Exited | SessionStatus::Error,
                            ..
                        }
                )
                || matches!(
                    &ev.body,
                    EventBody::System { detail, .. } if is_retry_system_notice(detail.as_ref())
                );
            if needs_turn_update {
                let mut turn_rt = rt.turn.lock().unwrap();
                if let Some(ref ckpt) = prepared_ckpt {
                    turn_rt.next_checkpoint_turn = turn_rt.next_checkpoint_turn.max(ckpt.turn);
                }
                match &ev.body {
                    EventBody::UserMessage { text, origin, .. } => {
                        if start_turn {
                            if origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                                turn_rt.active_schedule_id =
                                    crate::scheduler::schedule_id_from_message(text);
                            } else {
                                turn_rt.active_schedule_id = None;
                            }
                        } else if origin.is_none() || human_takeover {
                            turn_rt.active_schedule_id = None;
                        }
                    }
                    EventBody::Thinking { .. } => {
                        turn_rt.live_thinking.clear();
                    }
                    EventBody::AssistantText { .. } => {
                        turn_rt.live_text.clear();
                        turn_rt.live_thinking.clear();
                    }
                    EventBody::ToolCall { input, .. } => {
                        if !is_subagent_bind_tool_call(input) {
                            turn_rt.live_text.clear();
                            turn_rt.live_thinking.clear();
                        }
                    }
                    EventBody::Error { .. } => {
                        turn_rt.live_text.clear();
                        turn_rt.live_thinking.clear();
                    }
                    EventBody::System { detail, .. } if is_retry_system_notice(detail.as_ref()) => {
                        turn_rt.live_text.clear();
                        turn_rt.live_thinking.clear();
                    }
                    EventBody::TurnEnd { .. } => {
                        turn_rt.active_schedule_id = None;
                        turn_rt.live_text.clear();
                        turn_rt.live_thinking.clear();
                        turn_rt.sealed_text.clear();
                        turn_rt.sealed_thinking.clear();
                        turn_rt.last_text.clear();
                    }
                    EventBody::Cleared {}
                    | EventBody::Rewound { .. }
                    | EventBody::Interrupted { .. }
                    | EventBody::Status {
                        status: SessionStatus::Exited | SessionStatus::Error,
                        ..
                    } => {
                        turn_rt.active_schedule_id = None;
                        turn_rt.live_text.clear();
                        turn_rt.live_thinking.clear();
                        turn_rt.sealed_text.clear();
                        turn_rt.sealed_thinking.clear();
                    }
                    _ => {}
                }
            }
        }
        if changed {
            if let Err(e) = self.store.save_session(&info) {
                crate::warn!("failed to save state for session {sid}: {e}");
            }
        }
        self.publish(
            Some(sid.to_string()),
            methods::EV_SESSION_EVENT,
            json!({ "sessionId": sid, "event": ev }),
        );
        if changed {
            rt.activity_push.lock().unwrap().0 = ts;
            self.broadcast_updated(&info);
        }
        drop(_persist);
        drop(_delivery);
        self.collab.on_session_event(self, sid, &ev.body, &info);
        if !changed && activity {
            self.push_activity(&rt, ts);
        }
        if !trimmed_refs.is_empty() {
            if let Some(ref ckpt) = prepared_ckpt {
                run_off_tokio_worker(|| {
                    crate::gitops::delete_refs(&ckpt.cwd, &trimmed_refs);
                });
            }
        }
        // In-app notifications: the client decides whether to show them based on its own preferences
        if let Some((title, title_detail, body, body_detail)) = notify {
            let mut p = json!({ "sessionId": sid, "title": title, "body": body,
                        "kind": if kind_turn_end { "turn_end" } else { "permission" } });
            if let Some(td) = title_detail {
                p["titleDetail"] = json!(td);
            }
            if let Some(bd) = body_detail {
                p["bodyDetail"] = json!(bd);
            }
            if let Some(pid) = &info.parent_id {
                p["parentId"] = json!(pid);
            }
            if info.side_chat {
                p["sideChat"] = json!(true);
            }
            if info.review.is_some() {
                p["review"] = json!(true);
            }
            if let Some(n) = limit_notice {
                p["kind"] = json!("rate_limit");
                p["limit"] = n;
            }
            self.publish(None, methods::EV_NOTIFY, p);
        }
        EmitUserCommit {
            seq: ev.seq,
            prev_turn,
            started_new_turn,
            prev_user_taken_over,
            user_taken_over_changed,
        }
    }

    /// Capture the post-turn hidden git snapshot and compute per-turn diff stats before persisting `TurnEnd`.
    /// Offloads the synchronous git subprocesses off Tokio multi-thread worker threads while preserving
    /// strict ordering before `TurnEnd` / `Idle` is broadcast.
    fn prepare_turn_checkpoint(&self, rt: &Arc<SessionRt>, active: ActiveCheckpoint) -> Option<PreparedCheckpoint> {
        run_off_tokio_worker(|| self.prepare_turn_checkpoint_blocking(rt, active))
    }

    fn prepare_turn_checkpoint_blocking(
        &self,
        rt: &Arc<SessionRt>,
        active: ActiveCheckpoint,
    ) -> Option<PreparedCheckpoint> {
        let (sid, cwd) = {
            let i = rt.info.lock().unwrap();
            (i.id.clone(), i.cwd.clone())
        };
        let end_ref = active
            .base_ref
            .strip_suffix("-base")
            .map(|p| format!("{p}-end"))
            .unwrap_or_else(|| format!("{}{sid}/t{}-end", crate::gitops::CHECKPOINT_PREFIX, active.turn));
        let Ok(Some(end_tree)) = crate::gitops::capture_checkpoint(&cwd, &end_ref) else {
            crate::gitops::delete_ref(&cwd, &active.base_ref);
            return None;
        };
        let concurrent = active.shared_concurrent || self.has_concurrent_turn_in_cwd(&sid, &active.worktree_key);
        let mut rel_paths: Vec<String> = Vec::new();
        let changed = if end_tree == active.base_tree {
            None
        } else if concurrent {
            let mut seen = std::collections::BTreeSet::new();
            for raw in rt.turn.lock().unwrap().turn_files.iter() {
                if let Some(rel) = crate::gitops::normalize_repo_rel(&cwd, raw) {
                    seen.insert(rel);
                }
            }
            rel_paths = seen.into_iter().collect();
            if rel_paths.is_empty() {
                None
            } else {
                match crate::gitops::diff_stat_refs_filtered(&cwd, &active.base_ref, &end_ref, Some(&rel_paths)) {
                    Ok((fc, a, d)) if fc > 0 => Some((fc, a, d)),
                    _ => None,
                }
            }
        } else {
            match crate::gitops::diff_stat_refs(&cwd, &active.base_ref, &end_ref) {
                Ok((fc, a, d)) if fc > 0 => Some((fc, a, d)),
                _ => None,
            }
        };
        let Some((files_changed, added, deleted)) = changed else {
            crate::gitops::delete_refs(&cwd, &[active.base_ref, end_ref]);
            return None;
        };
        Some(PreparedCheckpoint {
            turn: active.turn,
            user_seq: active.user_seq,
            base_ref: active.base_ref,
            end_ref,
            cwd,
            files_changed,
            added,
            deleted,
            paths: rel_paths,
        })
    }

    /// Detect concurrent active turns sharing the same Git worktree root and mark both checkpoints as concurrent so stats never mix
    pub(super) fn mark_concurrent_checkpoints(&self, sid: &str, target_key: &str) -> bool {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let mut hit = false;
        for other in list {
            let (eligible, other_cwd, is_busy) = {
                let i = other.info.lock().unwrap();
                let eligible = i.id != sid
                    && i.parent_id.is_none()
                    && i.workspace_dir.is_none()
                    && i.tool.has_process()
                    && i.tool != ToolKind::Shell;
                let is_busy = matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    || i.turn.as_ref().is_some_and(|t| t.ended_at.is_none());
                (eligible, i.cwd.clone(), is_busy)
            };
            if !eligible {
                continue;
            }
            {
                let mut turn_rt = other.turn.lock().unwrap();
                if let Some(ref mut ckpt) = turn_rt.active_checkpoint {
                    if ckpt.worktree_key == target_key {
                        ckpt.shared_concurrent = true;
                        hit = true;
                    }
                    continue;
                }
            }
            if is_busy && checkpoint_worktree_key(&other_cwd) == target_key {
                hit = true;
                let mut turn_rt = other.turn.lock().unwrap();
                if let Some(ref mut ckpt) = turn_rt.active_checkpoint {
                    if ckpt.worktree_key == target_key {
                        ckpt.shared_concurrent = true;
                    }
                }
            }
        }
        hit
    }

    pub(super) fn has_concurrent_turn_in_cwd(&self, sid: &str, target_key: &str) -> bool {
        let list: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        list.into_iter().any(|other| {
            let (eligible, other_cwd, is_busy) = {
                let i = other.info.lock().unwrap();
                let eligible = i.id != sid
                    && i.parent_id.is_none()
                    && i.workspace_dir.is_none()
                    && i.tool.has_process()
                    && i.tool != ToolKind::Shell;
                let is_busy = matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                    || i.turn.as_ref().is_some_and(|t| t.ended_at.is_none());
                (eligible, i.cwd.clone(), is_busy)
            };
            if !eligible {
                return false;
            }
            if let Some(ref ckpt) = other.turn.lock().unwrap().active_checkpoint {
                return ckpt.worktree_key == target_key;
            }
            is_busy && checkpoint_worktree_key(&other_cwd) == target_key
        })
    }

    pub(super) fn persist_info(&self, rt: &SessionRt, f: impl FnOnce(&mut SessionInfo) -> bool) -> Result<Option<SessionInfo>> {
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            bail!(AppError::coded(error_codes::NOT_FOUND, "session.deleted", "Session has been deleted"));
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            if !f(&mut i) {
                return Ok(None);
            }
            i.clone()
        };
        self.store.save_session(&info)?;
        self.broadcast_updated(&info);
        Ok(Some(info))
    }

    pub(crate) fn persist_info_best_effort(&self, rt: &SessionRt, f: impl FnOnce(&mut SessionInfo) -> bool) -> Option<SessionInfo> {
        let _persist = rt.persist_lock.lock().unwrap();
        if rt.deleted.load(Ordering::Acquire) {
            return None;
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            if !f(&mut i) {
                return None;
            }
            i.clone()
        };
        if let Err(e) = self.store.save_session(&info) {
            crate::warn!("failed to save state for session {}: {e}", info.id);
        }
        self.broadcast_updated(&info);
        Some(info)
    }

    /// set_info for the hub's own changes, which don't belong to one process
    pub(crate) fn set_info_any(&self, rt: &SessionRt, f: impl FnOnce(&mut SessionInfo) -> bool) {
        let _ = self.persist_info_best_effort(rt, f);
    }

    pub(super) fn set_info(&self, sid: &str, gen: u64, f: impl FnOnce(&mut SessionInfo) -> bool) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        let _persist = rt.persist_lock.lock().unwrap();
        if self.alive(sid, gen).is_none() {
            return;
        }
        let info = {
            let mut i = rt.info.lock().unwrap();
            if !f(&mut i) {
                return;
            }
            i.clone()
        };
        if let Err(e) = self.store.save_session(&info) {
            crate::warn!("failed to save state for session {sid}: {e}");
        }
        self.broadcast_updated(&info);
    }

    pub(super) fn term_output(&self, sid: &str, gen: u64, data: &[u8]) {
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        {
            let mut t = rt.term.lock().unwrap();
            t.extend(data);
            if t.len() > TERM_BUF_MAX {
                let drop = t.len() - TERM_BUF_MAX;
                t.drain(..drop);
            }
        }
        use base64::Engine;
        self.publish(
            Some(sid.to_string()),
            methods::EV_PTY_OUTPUT,
            json!({ "sessionId": sid,
                    "data": base64::engine::general_purpose::STANDARD.encode(data) }),
        );
    }

    /// Adapter exited: clear pending approvals and mark exited
    pub(super) fn exited(&self, sid: &str, gen: u64, message: Option<String>, detail: Option<ErrorDetail>) {
        // Close the run even for an old generation (a process swap invalidates it before the old process exits)
        if let Ok(rt) = self.get(sid) {
            if let Some(r) = rt.proc.lock().unwrap().runs.iter_mut().find(|r| r.gen == gen && r.end.is_none()) {
                r.end = Some(now_ms());
            }
        }
        let Some(rt) = self.alive(sid, gen) else {
            return;
        };
        // Abort any in-flight in-chat desktop confirmation prompts and hooks for this exited session.
        self.desktop.cancel_pending_confirms(self, sid);
        let pending: Vec<String> = rt.turn.lock().unwrap().pending.drain().collect();
        for request_id in pending {
            self.emit_inner(
                sid,
                gen,
                EventBody::PermissionResolved {
                    request_id,
                    option_id: "cancelled".into(),
                    answers: vec![],
                },
                false,
                false,
            );
        }
        // The process is gone, and so are its background tasks and watches
        rt.watch_active.store(false, std::sync::atomic::Ordering::Relaxed);
        self.set_info(sid, gen, |i| {
            let changed = i.model_config_pending || !i.background_tasks.is_empty();
            i.model_config_pending = false;
            i.background_tasks.clear();
            changed
        });
        let failed = message.is_some();
        if let Some(m) = &message {
            let tool = rt.info.lock().unwrap().tool;
            crate::warn!("{} session {sid} exited with error: {m}", tool.as_str());
            self.emit_inner(
                sid,
                gen,
                EventBody::Error {
                    message: m.clone(),
                    detail: detail.clone(),
                },
                false,
                false,
            );
        }
        self.emit(
            sid,
            gen,
            EventBody::Status {
                status: if failed {
                    SessionStatus::Error
                } else {
                    SessionStatus::Exited
                },
                message,
                detail,
            },
        );
        // A failure still allows sending another message to trigger a restart, so after Error everything falls back to Exited semantics, handled by send.
        // Fence clearing `cmd` on `proc.generation == gen` so an exiting old generation can never clobber a newly launched replacement process.
        rt.proc.lock().unwrap().clear_cmd_for_generation(gen);
    }
}

/// Start a new turn unless one is open (returns true when a new turn was opened)
fn begin_turn(rt: &SessionRt, info: &mut SessionInfo, ts: i64) -> bool {
    if info.turn.as_ref().map_or(true, |t| t.ended_at.is_some()) {
        rt.turn.lock().unwrap().turn_files.clear();
        info.turn = Some(TurnInfo { started_at: ts, ..Default::default() });
        true
    } else {
        false
    }
}

/// First non-empty line, trimmed and truncated
fn one_line(text: &str, max: usize) -> String {
    truncate(text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(""), max)
}

/// The concrete thing an approval is about, from the request input: a command, else a file path, else a URL / pattern
fn pending_detail(input: &Value) -> Option<(String, &'static str)> {
    let cmd = match &input["command"] {
        Value::String(c) => Some(c.clone()),
        Value::Array(a) => Some(a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")),
        _ => None,
    };
    if let Some(c) = cmd.map(|c| crate::util::strip_shell_wrapper(c.trim())).filter(|c| !c.trim().is_empty()) {
        return Some((truncate(c.trim(), 300), "command"));
    }
    let first = |keys: &[&str]| keys.iter().find_map(|k| input[*k].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string));
    if let Some(p) = first(&["file_path", "path", "notebook_path"]) {
        return Some((truncate(&p, 300), "file"));
    }
    first(&["url", "pattern", "query"]).map(|v| (truncate(&v, 300), "other"))
}

fn pending_brief(
    request_id: &str,
    tool_name: &str,
    title: &str,
    title_detail: Option<ErrorDetail>,
    input: &Value,
    options: &[PermissionOption],
    question: bool,
    at: i64,
) -> PendingBrief {
    let detail = if question { None } else { pending_detail(input) };
    PendingBrief {
        request_id: request_id.to_string(),
        tool_name: tool_name.to_string(),
        title: one_line(title, 200),
        title_detail,
        detail_kind: detail.as_ref().map(|d| d.1.to_string()),
        detail: detail.map(|d| d.0),
        at,
        question,
        options: if question { vec![] } else { options.to_vec() },
    }
}

/// Notification body: strip Markdown markup, flatten into one line, truncate to max characters
fn snippet(text: &str, max: usize) -> String {
    let one: String = text
        .lines()
        .map(|l| l.trim().trim_start_matches(['#', '>', '-', '*']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect::<Vec<_>>()
        .join(" ")
        .replace("**", "")
        .replace('`', "");
    truncate(&one, max)
}

pub(super) fn checkpoint_worktree_key(cwd: &str) -> String {
    let dir = crate::paths::expand(cwd);
    let base = crate::gitops::repo_root(&dir).unwrap_or(dir);
    let canon = base.canonicalize().unwrap_or(base);
    norm_cwd(&canon.to_string_lossy())
}

/// Run synchronous blocking work (such as git checkpoint subprocesses) off Tokio multi-thread
/// worker threads via `block_in_place` so unrelated sessions never stall, while preserving exact
/// causal ordering and avoiding panics on `current_thread` runtimes or non-Tokio threads.
/// Note: `block_in_place` moves the current worker thread into Tokio's blocking pool where it
/// retires after `thread_keep_alive`; long-lived Linux child processes therefore spawn via
/// `proctree::spawn` / `proctree::run_on_spawner` so `PR_SET_PDEATHSIG` never fires early.
fn run_off_tokio_worker<R>(f: impl FnOnce() -> R) -> R {
    if matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    ) {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}
