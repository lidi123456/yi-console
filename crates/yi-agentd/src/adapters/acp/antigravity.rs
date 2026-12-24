use super::{content_text, listed_models, meta_tool_name, Pending, Seg, State, ToolState};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use yi_proto::*;

/// Per-process Antigravity (`agy acp`) state isolated from other ACP providers.
#[derive(Default)]
pub(super) struct AgyState {
    /// Antigravity (`agy acp`): tracks asynchronous subagents and background tasks spawned in the current turn
    pub(super) enabled: bool,
    /// Antigravity: the thinking level chosen in Yi Console, kept on the tool's `thought_level` option. agy resets the
    /// option to its default on every model switch, so it is set again whenever the tool reports a different value
    pub(super) effort: Option<String>,
    /// Antigravity: models reported by the session (with each model's supported thinking levels) and the active model id
    pub(super) models: Vec<ModelOption>,
    pub(super) model: Option<String>,
    /// Levels the tool offers for the current model, and the one it is on
    pub(super) thought_levels: Vec<String>,
    pub(super) thought_current: Option<String>,
    /// Text of the turn's last reply (Antigravity reports a used-up quota only as reply text)
    pub(super) last_reply: String,
    /// Trimmed user prompt text for the active turn, used to anchor transcript scans past late-flushed prior turns
    pub(super) prompt_text: String,
    /// True when the previous prompt still had an unsettled `pending_flush` at the start of this prompt
    pub(super) await_prompt_user_input: bool,
    /// Live `Seg::Agent` replies (and mid-turn steer boundaries) flushed via ACP awaiting transcript reconciliation
    pub(super) pending_flushed_replies: VecDeque<AgyPendingReplyEntry>,
    /// Monotonic parent transcript cursor strictly past all prompt replies already flushed to the session timeline
    pub(super) flushed_reply_until: usize,
    pub(super) pre_turn_steps: usize,
    /// Active manual `/compact` turn on Antigravity (confirmed via a `CHECKPOINT` step in the transcript)
    pub(super) compact: Option<AgyCompact>,
    /// Last token count reported by ACP `usage_update` on Antigravity
    pub(super) context_tokens: Option<u64>,
    /// Transcript step indices of `CHECKPOINT` steps already turned into `EventBody::Compact`
    pub(super) seen_checkpoints: HashSet<usize>,
    /// First possible wakeup step after the prompt or the last finished wakeup
    pub(super) wake_from: usize,
    /// Finished prompt metadata awaiting its late-flushed PLANNER_RESPONSE on disk
    pub(super) pending_flush: Option<AgyPendingPromptFlush>,
    /// Parent transcript step count known to be at or past agy's own ACP stream cursor
    pub(super) last_streamed_steps: usize,
    pub(super) next_call_seq: u64,
    pub(super) pending_calls: HashMap<String, AgyPendingCall>,
    pub(super) send_baselines: HashMap<String, usize>,
    pub(super) prompt_subs: HashMap<String, AgySubagentTracker>,
    pub(super) prompt_sub_order: Vec<String>,
    pub(super) prompt_discover_step: usize,
    pub(super) prompt_discover_open: VecDeque<(String, Value)>,
    pub(super) open_bg_calls: VecDeque<(String, String)>,
    pub(super) bg_tasks: Vec<AgyBgTask>,
    pub(super) parent_transcript: AgyTranscript,
    pub(super) seen_system_steps: HashSet<usize>,
    /// Monotonic prompt counter used to fence in-flight `PromptBg`, `Watch`, and `Idle` refresh batches.
    pub(super) prompt_gen: u64,
    /// Monotonic watch counter bumped whenever a new `AgyWatch` is installed or replaced.
    pub(super) watch_gen: u64,
    pub(super) watch: Option<AgyWatch>,
    /// Subagents / background tasks still running when a new prompt went out: the prompt's own watch picks them up when it returns
    pub(super) carry: AgyCarry,
    /// Active pre-turn replay guard during an Antigravity `session/prompt`
    pub(super) replay: Option<AgyReplayGuard>,
    pub(super) replay_hidden: HashSet<String>,
}

impl AgyState {
    pub(super) fn next_call_seq(&mut self) -> u64 {
        self.next_call_seq += 1;
        self.next_call_seq
    }

    pub(super) fn install_watch(&mut self, watch: AgyWatch) -> &mut AgyWatch {
        self.watch_gen = self.watch_gen.wrapping_add(1);
        self.watch.insert(watch)
    }

    pub(super) fn preserve_parent_from(&mut self, watch: &mut AgyWatch) {
        if !watch.parent.steps.is_empty() && !watch.parent.seeded {
            self.parent_transcript = std::mem::take(&mut watch.parent);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum AgyWakeReplayItem {
    Thinking(String),
    Assistant(String),
    Tool { name: String, input: Value },
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum AgyHistoryItem {
    User(String),
    Thinking(String),
    Assistant(String),
    Tool { name: String, input: Value },
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum AgyReplayAction {
    Drop,
    StripPrefix(String),
    Pass,
}

#[derive(Debug, Clone, Default)]
pub(super) struct AgyReplayGuard {
    /// Trimmed user prompt text for the active turn; used to detect agy's live `user_message_chunk` echo
    pub(super) prompt_text: String,
    /// Wakeup steps already streamed by `AgyWatch` before `session/resume` ran
    pub(super) unresumed: VecDeque<AgyWakeReplayItem>,
    /// Pre-turn transcript items (`steps[from..pre_turn_steps]`) that agy could replay before answering
    pub(super) history: Vec<AgyHistoryItem>,
    /// Independent monotonic cursors per kind so concatenated thoughts/replies don't skip interleaved tool calls
    pub(super) thought_cursor: usize,
    pub(super) tool_cursor: usize,
    /// Consumed historical tool indices; lets out-of-order parallel tool calls match once even behind `tool_cursor`
    pub(super) used_tools: HashSet<usize>,
    pub(super) assistant_cursor: usize,
    pub(super) user_cursor: usize,
    /// Highest history index (+1) matched by any non-user item so far (anchors historical USER_INPUT lookup)
    pub(super) max_consumed: usize,
    /// True once at least one pre-turn item has been matched and suppressed in this prompt
    pub(super) replaying: bool,
    /// Accumulated `user_message_chunk` buffer for the current echoed user message
    pub(super) user_buf: String,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgyRefreshKind {
    Watch,
    PromptBg,
    Idle,
}

pub(super) struct AgyRefreshRequest {
    pub(super) kind: AgyRefreshKind,
    pub(super) prompt_gen: u64,
    pub(super) watch_gen: u64,
    pub(super) brain_dir: PathBuf,
    pub(super) parent_sid: String,
    pub(super) parent: AgyTranscriptCursor,
    pub(super) subs: Vec<(String, AgyTranscriptCursor)>,
}

pub(super) struct AgyRefreshBatch {
    pub(super) kind: AgyRefreshKind,
    pub(super) prompt_gen: u64,
    pub(super) watch_gen: u64,
    pub(super) brain_dir: PathBuf,
    pub(super) parent_sid: String,
    pub(super) parent: AgyTranscriptDelta,
    pub(super) subs: Vec<(String, AgyTranscriptDelta)>,
}

pub(super) fn snapshot_agy_refresh(agy: &AgyState, st: &State, idle: bool) -> Option<AgyRefreshRequest> {
    snapshot_agy_refresh_with_dir(agy, st, idle, agy_brain_dir())
}

pub(super) fn snapshot_agy_refresh_with_dir(
    agy: &AgyState,
    st: &State,
    idle: bool,
    brain_dir: PathBuf,
) -> Option<AgyRefreshRequest> {
    if !agy.enabled {
        return None;
    }
    let parent_sid = st.session_id.clone()?;
    if idle {
        return Some(AgyRefreshRequest {
            kind: AgyRefreshKind::Idle,
            prompt_gen: agy.prompt_gen,
            watch_gen: agy.watch_gen,
            brain_dir,
            parent_sid,
            parent: agy.parent_transcript.idle_cursor(),
            subs: Vec::new(),
        });
    }
    if let Some(watch) = agy.watch.as_ref() {
        let subs = watch
            .subagent_order
            .iter()
            .filter_map(|id| {
                watch
                    .subagents
                    .get(id)
                    .map(|tracker| (id.clone(), tracker.transcript.loaded_cursor()))
            })
            .collect();
        return Some(AgyRefreshRequest {
            kind: AgyRefreshKind::Watch,
            prompt_gen: agy.prompt_gen,
            watch_gen: agy.watch_gen,
            brain_dir: watch.brain_dir.clone(),
            parent_sid: watch.parent_sid.clone(),
            parent: watch.parent.loaded_cursor(),
            subs,
        });
    }
    let mut subs = Vec::new();
    let mut seen = HashSet::new();
    for id in &agy.prompt_sub_order {
        if let Some(tracker) = agy.prompt_subs.get(id).filter(|t| !t.done) {
            if seen.insert(id.clone()) {
                subs.push((id.clone(), tracker.transcript.loaded_cursor()));
            }
        }
    }
    for (id, tracker) in &agy.carry.subs {
        if !tracker.done && seen.insert(id.clone()) {
            subs.push((id.clone(), tracker.transcript.loaded_cursor()));
        }
    }
    Some(AgyRefreshRequest {
        kind: AgyRefreshKind::PromptBg,
        prompt_gen: agy.prompt_gen,
        watch_gen: agy.watch_gen,
        brain_dir,
        parent_sid,
        parent: agy.parent_transcript.loaded_cursor(),
        subs,
    })
}

pub(super) fn run_agy_refresh(req: AgyRefreshRequest) -> AgyRefreshBatch {
    let parent = compute_agy_transcript_delta(&req.parent, &req.brain_dir, &req.parent_sid);
    let subs = req
        .subs
        .into_iter()
        .map(|(sub_id, cursor)| {
            let delta = compute_agy_transcript_delta(&cursor, &req.brain_dir, &sub_id);
            (sub_id, delta)
        })
        .collect();
    AgyRefreshBatch {
        kind: req.kind,
        prompt_gen: req.prompt_gen,
        watch_gen: req.watch_gen,
        brain_dir: req.brain_dir,
        parent_sid: req.parent_sid,
        parent,
        subs,
    }
}

/// Antigravity: record the `thought_level` option from a configOptions list (absent: the model has no levels)
pub(super) fn read_thought_level(agy: &mut AgyState, v: &Value) {
    let Some(options) = v["configOptions"].as_array() else { return };
    if let Some(model) = options.iter().find(|o| o["id"] == "model").and_then(|o| o["currentValue"].as_str()) {
        agy.model = Some(model.to_string());
    }
    let option = options.iter().find(|o| o["category"] == "thought_level");
    agy.thought_levels = option.and_then(|o| o["options"].as_array()).into_iter().flatten()
        .filter_map(|o| o["value"].as_str().map(str::to_string)).collect();
    agy.thought_current = option.and_then(|o| o["currentValue"].as_str()).map(str::to_string);
}

/// Antigravity: true unless the active model is known in `agy_models` and does not offer `effort`
pub(super) fn agy_model_supports_effort(agy: &AgyState, effort: &str) -> bool {
    let Some(model) = agy.model.as_deref() else { return true };
    let Some(opt) = agy.models.iter().find(|m| m.id == model) else { return true };
    opt.efforts.iter().any(|e| e == effort)
}

/// Antigravity: one-shot reset back to the active model's default level when the user clears thinking level
pub(super) fn reset_effort_to_default(agy: &mut AgyState, st: &mut State) -> Option<Value> {
    if st.loading || st.session_id.is_none() || st.pending.values().any(|p| matches!(p, Pending::SetModel | Pending::SetEffort)) {
        return None;
    }
    let default = agy
        .model
        .as_deref()
        .and_then(|id| agy.models.iter().find(|m| m.id == id))
        .map(|m| m.default_effort.as_str())
        .filter(|d| !d.is_empty())
        .unwrap_or("medium")
        .to_string();
    if agy.thought_current.as_deref() == Some(default.as_str())
        || !agy.thought_levels.contains(&default)
        || !agy_model_supports_effort(agy, &default)
    {
        return None;
    }
    agy.thought_current = Some(default.clone());
    Some(st.req(Pending::SetEffort, "session/set_config_option",
        json!({"sessionId":st.session_id,"configId":"thought_level","value":default})))
}

/// Antigravity: set the chosen thinking level when the tool is on another one and the current model offers it
pub(super) fn next_effort(agy: &mut AgyState, st: &mut State) -> Option<Value> {
    let want = agy.effort.clone()?;
    if st.loading || st.session_id.is_none() || st.pending.values().any(|p| matches!(p, Pending::SetModel | Pending::SetEffort))
        || agy.thought_current.as_deref() == Some(want.as_str())
        || !agy.thought_levels.contains(&want)
        || !agy_model_supports_effort(agy, &want) {
        return None;
    }
    agy.thought_current = Some(want.clone());
    Some(st.req(Pending::SetEffort, "session/set_config_option",
        json!({"sessionId":st.session_id,"configId":"thought_level","value":want})))
}

/// Antigravity's ACP mode for a permission mode. Allow-all stays in default: every request it asks about is answered here
pub(super) fn antigravity_mode(perm: &str) -> &'static str {
    match perm {
        "acceptEdits" => "accept-edits",
        "auto" => "auto",
        "plan" => "plan",
        _ => "default",
    }
}


pub(super) fn extract_agy_user_text(raw: &str) -> String {
    if let Some((_, rest)) = raw.split_once("<USER_REQUEST>") {
        if let Some((inner, _)) = rest.split_once("</USER_REQUEST>") {
            return inner.trim().to_string();
        }
    }
    raw.trim().to_string()
}

pub(super) fn extract_agy_history(steps: &[Value]) -> Vec<AgyHistoryItem> {
    let mut items = vec![];
    for step in steps {
        match step["type"].as_str().unwrap_or("") {
            "USER_INPUT" => {
                let text = extract_agy_user_text(step["content"].as_str().unwrap_or(""));
                if !text.is_empty() {
                    items.push(AgyHistoryItem::User(text));
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(thinking) = step["thinking"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    items.push(AgyHistoryItem::Thinking(thinking.to_string()));
                }
                for tc in step["tool_calls"].as_array().into_iter().flatten() {
                    let name = tc["name"].as_str().unwrap_or("").to_string();
                    if !name.is_empty() {
                        items.push(AgyHistoryItem::Tool { name, input: tc["args"].clone() });
                    }
                }
                if let Some(content) = step["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    items.push(AgyHistoryItem::Assistant(content.to_string()));
                }
            }
            "ERROR_MESSAGE" => {
                if let Some(raw) = step["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let clean = raw.strip_prefix("Error:").map(str::trim).unwrap_or(raw);
                    if !clean.is_empty() {
                        items.push(AgyHistoryItem::Assistant(clean.to_string()));
                    }
                }
            }
            _ => {}
        }
    }
    items
}

pub(super) fn strip_agy_warning_banner(rem: &str) -> Option<&str> {
    let after_mark = rem.strip_prefix('⚠')?;
    // A warning banner runs until a newline, the next '⚠', or the end of the segment.
    let end = after_mark
        .find(['\n', '⚠'])
        .map(|i| '⚠'.len_utf8() + i)
        .unwrap_or(rem.len());
    Some(rem[end..].trim_start())
}

pub(super) fn user_echo_matches(echoed: &str, prompt_text: &str) -> bool {
    let echoed = extract_agy_user_text(echoed);
    if echoed.is_empty() {
        return false;
    }
    if prompt_text.is_empty() {
        return true;
    }
    echoed == prompt_text || echoed.ends_with(prompt_text)
}

pub(super) fn consume_agy_unresumed(prefix: &mut VecDeque<AgyWakeReplayItem>, matches: impl Fn(&AgyWakeReplayItem) -> bool) -> bool {
    if prefix.is_empty() {
        return false;
    }
    if prefix.front().is_some_and(&matches) {
        prefix.pop_front();
        return true;
    }
    // agy may skip Thinking steps when replaying inside session/prompt
    let skip_thinking = prefix.iter().take_while(|it| matches!(it, AgyWakeReplayItem::Thinking(_))).count();
    if skip_thinking > 0 && prefix.get(skip_thinking).is_some_and(&matches) {
        prefix.drain(..=skip_thinking);
        return true;
    }
    false
}

impl AgyReplayGuard {
    pub(super) fn new(prompt_text: &str, unresumed: VecDeque<AgyWakeReplayItem>, history: Vec<AgyHistoryItem>) -> Option<Self> {
        if unresumed.is_empty() && history.is_empty() {
            return None;
        }
        Some(Self {
            prompt_text: prompt_text.trim().to_string(),
            unresumed,
            history,
            thought_cursor: 0,
            tool_cursor: 0,
            used_tools: HashSet::new(),
            assistant_cursor: 0,
            user_cursor: 0,
            max_consumed: 0,
            replaying: false,
            user_buf: String::new(),
        })
    }

    pub(super) fn text_cursor(&self, seg: Seg) -> usize {
        match seg {
            Seg::Thought => self.thought_cursor,
            Seg::Agent => self.assistant_cursor,
            Seg::User => self.user_cursor,
        }
    }

    pub(super) fn set_text_cursor(&mut self, seg: Seg, pos: usize) {
        match seg {
            Seg::Thought => self.thought_cursor = pos,
            Seg::Agent => self.assistant_cursor = pos,
            Seg::User => self.user_cursor = pos,
        }
        if seg != Seg::User {
            self.max_consumed = self.max_consumed.max(pos);
        }
    }

    /// Handle a `user_message_chunk` during an Antigravity live prompt. Returns `true` when this echo
    /// belongs to the current prompt and the replay guard should be disarmed.
    pub(super) fn on_user_chunk(&mut self, text: &str) -> bool {
        self.user_buf.push_str(text);
        let echoed = extract_agy_user_text(&self.user_buf);
        if echoed.is_empty() {
            return false;
        }
        if !self.replaying {
            if user_echo_matches(&echoed, &self.prompt_text) {
                return true;
            }
            if let Some(off) = self.history[self.user_cursor..].iter().position(|it| matches!(it, AgyHistoryItem::User(u) if u == &echoed)) {
                let idx = self.user_cursor + off;
                if idx + 1 < self.history.len() {
                    self.user_cursor = idx + 1;
                    self.replaying = true;
                    self.user_buf.clear();
                }
            }
            return false;
        }
        // Inside an active multi-turn replay: only advance past an old USER_INPUT if non-user history still follows it.
        let start = self.user_cursor.max(self.max_consumed);
        if let Some(off) = self.history[start..].iter().position(|it| matches!(it, AgyHistoryItem::User(u) if u == &echoed)) {
            let idx = start + off;
            let has_following = self.history[idx + 1..].iter().any(|it| !matches!(it, AgyHistoryItem::User(_)));
            if has_following {
                self.user_cursor = idx + 1;
                self.user_buf.clear();
                return false;
            }
        }
        user_echo_matches(&echoed, &self.prompt_text)
    }

    pub(super) fn clear_user_buf(&mut self) {
        self.user_buf.clear();
    }

    /// True if `buf` could still be a prefix of a pre-turn replay item (hold transient deltas until flush).
    pub(super) fn might_match_prefix(&self, seg: Seg, buf: &str) -> bool {
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            return true;
        }
        if seg == Seg::Agent && self.replaying && trimmed.starts_with('⚠') {
            return true;
        }
        let check = |h: &str| -> bool {
            if h.is_empty() {
                return false;
            }
            if h.starts_with(trimmed) || trimmed.starts_with(h) {
                return true;
            }
            if seg == Seg::Agent {
                if let Some(after) = trimmed.strip_prefix('⚠').map(str::trim_start) {
                    return after.is_empty() || h.starts_with(after) || after.starts_with(h);
                }
            }
            false
        };
        if self.unresumed.iter().any(|it| match (seg, it) {
            (Seg::Thought, AgyWakeReplayItem::Thinking(h)) => check(h),
            (Seg::Agent, AgyWakeReplayItem::Assistant(h)) => check(h),
            _ => false,
        }) {
            return true;
        }
        let cursor = self.text_cursor(seg);
        self.history[cursor..].iter().any(|it| match (seg, it) {
            (Seg::Thought, AgyHistoryItem::Thinking(h)) => check(h),
            (Seg::Agent, AgyHistoryItem::Assistant(h)) => check(h),
            _ => false,
        })
    }

    pub(super) fn consume_text(&mut self, seg: Seg, raw_text: &str) -> AgyReplayAction {
        self.user_buf.clear();
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            return AgyReplayAction::Drop;
        }
        let matched_unresumed = match seg {
            Seg::Thought => consume_agy_unresumed(&mut self.unresumed, |it| matches!(it, AgyWakeReplayItem::Thinking(t) if t == trimmed)),
            Seg::Agent => consume_agy_unresumed(&mut self.unresumed, |it| matches!(it, AgyWakeReplayItem::Assistant(t) if t == trimmed)),
            Seg::User => false,
        };
        if matched_unresumed {
            self.replaying = true;
            let cursor = self.text_cursor(seg);
            if let Some(off) = self.history[cursor..].iter().position(|it| match (seg, it) {
                (Seg::Thought, AgyHistoryItem::Thinking(h)) => h == trimmed,
                (Seg::Agent, AgyHistoryItem::Assistant(h)) => h == trimmed,
                _ => false,
            }) {
                self.set_text_cursor(seg, cursor + off + 1);
            }
            return AgyReplayAction::Drop;
        }
        let mut rem = trimmed;
        let mut scan = self.text_cursor(seg);
        let mut matched_any = false;
        let mut clean_boundary = false;
        while !rem.is_empty() {
            let exact = self.history[scan..].iter().position(|it| match (seg, it) {
                (Seg::Thought, AgyHistoryItem::Thinking(h)) => rem == h,
                (Seg::Agent, AgyHistoryItem::Assistant(h)) => {
                    rem == h || rem.strip_prefix('⚠').is_some_and(|r| r.trim() == h)
                }
                _ => false,
            });
            if let Some(off) = exact {
                scan += off + 1;
                rem = "";
                matched_any = true;
                break;
            }
            let mut best: Option<(usize, usize)> = None;
            for (off, it) in self.history[scan..].iter().enumerate() {
                let h = match (seg, it) {
                    (Seg::Thought, AgyHistoryItem::Thinking(h)) => h.as_str(),
                    (Seg::Agent, AgyHistoryItem::Assistant(h)) => h.as_str(),
                    _ => continue,
                };
                if h.is_empty() {
                    continue;
                }
                let consumed = if rem.starts_with(h) {
                    Some(h.len())
                } else if seg == Seg::Agent {
                    rem.strip_prefix('⚠').and_then(|after| {
                        let t = after.trim_start();
                        t.starts_with(h).then(|| (rem.len() - t.len()) + h.len())
                    })
                } else {
                    None
                };
                if let Some(len) = consumed {
                    if best.is_none_or(|(_, best_len)| len > best_len) {
                        best = Some((scan + off, len));
                    }
                }
            }
            if let Some((idx, len)) = best {
                let after = &rem[len..];
                clean_boundary = after.is_empty() || after.starts_with('\n');
                scan = idx + 1;
                rem = after.trim_start();
                matched_any = true;
                continue;
            }
            if seg == Seg::Agent && (self.replaying || matched_any) {
                // Quota/error banners are stored in agy's SQLite DB but omitted from transcript_full.jsonl.
                if let Some(rest) = strip_agy_warning_banner(rem) {
                    clean_boundary = true;
                    rem = rest;
                    matched_any = true;
                    continue;
                }
            }
            break;
        }
        if matched_any {
            if rem.is_empty() {
                self.set_text_cursor(seg, scan);
                self.replaying = true;
                return AgyReplayAction::Drop;
            }
            if self.replaying && clean_boundary {
                self.set_text_cursor(seg, scan);
                return AgyReplayAction::StripPrefix(rem.to_string());
            }
        }
        AgyReplayAction::Pass
    }

    pub(super) fn consume_tool(&mut self, name: &str, input: &Value) -> bool {
        self.user_buf.clear();
        let find_tool = |guard: &Self| {
            let matches = |i: usize| {
                !guard.used_tools.contains(&i)
                    && matches!(&guard.history[i], AgyHistoryItem::Tool { name: n, input: inp } if n == name && inp == input)
            };
            (guard.tool_cursor..guard.history.len())
                .find(|&i| matches(i))
                .or_else(|| (0..guard.tool_cursor).find(|&i| matches(i)))
        };
        if consume_agy_unresumed(&mut self.unresumed, |it| matches!(it, AgyWakeReplayItem::Tool { name: n, input: i } if n == name && i == input)) {
            self.replaying = true;
            if let Some(idx) = find_tool(self) {
                self.used_tools.insert(idx);
                self.tool_cursor = self.tool_cursor.max(idx + 1);
                self.max_consumed = self.max_consumed.max(idx + 1);
            }
            return true;
        }
        if let Some(idx) = find_tool(self) {
            self.used_tools.insert(idx);
            self.tool_cursor = self.tool_cursor.max(idx + 1);
            self.max_consumed = self.max_consumed.max(idx + 1);
            self.replaying = true;
            return true;
        }
        false
    }
}


/// Antigravity manual `/compact` turn in progress
pub(super) struct AgyCompact {
    pub(super) started: i64,
    pub(super) pre_tokens: Option<u64>,
}

pub(super) fn is_agy_checkpoint(step: &Value) -> bool {
    step["type"].as_str() == Some("CHECKPOINT") && step["status"].as_str() == Some("DONE")
}

pub(super) fn agy_step_usage(step: &Value) -> Option<Usage> {
    if step["status"].as_str() != Some("DONE")
        || !matches!(step["type"].as_str(), Some("PLANNER_RESPONSE" | "CHECKPOINT"))
    {
        return None;
    }
    let usage = Usage {
        input_tokens: step["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: step["output_tokens"].as_u64().unwrap_or(0),
        cache_read_tokens: step["cache_read_tokens"].as_u64().unwrap_or(0),
        cache_write_tokens: step["cache_write_tokens"].as_u64().unwrap_or(0),
        cost_usd: 0.0,
        credits: 0.0,
    };
    (usage.input_tokens + usage.output_tokens + usage.cache_read_tokens + usage.cache_write_tokens > 0)
        .then_some(usage)
}

pub(super) fn agy_step_input_tokens(step: &Value) -> Option<u64> {
    let total = step["input_tokens"].as_u64().unwrap_or(0) + step["cache_read_tokens"].as_u64().unwrap_or(0);
    (total > 0).then_some(total)
}

pub(super) fn agy_step_total_tokens(step: &Value) -> Option<u64> {
    let total = step["input_tokens"].as_u64().unwrap_or(0)
        + step["cache_read_tokens"].as_u64().unwrap_or(0)
        + step["output_tokens"].as_u64().unwrap_or(0);
    (total > 0).then_some(total)
}

pub(super) fn agy_last_step_tokens(steps: &[Value]) -> Option<u64> {
    steps
        .iter()
        .rev()
        .filter(|s| s["type"].as_str() == Some("PLANNER_RESPONSE"))
        .find_map(agy_step_total_tokens)
}

pub(super) fn agy_post_checkpoint_tokens(after: &[Value]) -> Option<u64> {
    after
        .iter()
        .take_while(|s| !is_agy_checkpoint(s))
        .filter(|s| s["type"].as_str() == Some("PLANNER_RESPONSE"))
        .find_map(agy_step_input_tokens)
}

/// Inspect Antigravity transcript steps appended during this prompt for `CHECKPOINT` compaction steps
/// (both manual `/compact` and automatic compaction) and settle any in-progress manual compaction
pub(super) fn settle_agy_compactions(
    agy: &mut AgyState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    steps: &[Value],
) {
    let manual_started = agy.compact.take();
    let is_manual_cmd = std::mem::take(&mut st.compact_manual);
    let checkpoints: Vec<usize> = steps
        .iter()
        .enumerate()
        .skip(agy.pre_turn_steps)
        .filter(|(idx, step)| is_agy_checkpoint(step) && !agy.seen_checkpoints.contains(idx))
        .map(|(idx, _)| idx)
        .collect();
    if !checkpoints.is_empty() {
        let mut last_post = None;
        for (pos, idx) in checkpoints.into_iter().enumerate() {
            agy.seen_checkpoints.insert(idx);
            let step = &steps[idx];
            let manual = pos == 0 && (is_manual_cmd || manual_started.is_some());
            let pre_tokens = agy_last_step_tokens(&steps[..idx])
                .or_else(|| (pos == 0).then(|| manual_started.as_ref().and_then(|m| m.pre_tokens)).flatten())
                .or_else(|| agy_step_input_tokens(step));
            let post_tokens = agy_post_checkpoint_tokens(&steps[idx + 1..]);
            last_post = post_tokens;
            let duration_ms = (pos == 0)
                .then(|| manual_started.as_ref().and_then(|m| u64::try_from((now_ms() - m.started).max(0)).ok()))
                .flatten();
            em.event(EventBody::Compact {
                phase: "done".into(),
                trigger: Some(if manual { "manual" } else { "auto" }.into()),
                pre_tokens,
                post_tokens,
                duration_ms,
            });
        }
        super::rearm_post_compaction_notices(st, Some(spec), em);
        // Bare `/compact` emits only the summarizer call's pre-compact `usage_update` with no follow-up turn.
        // Clear the gauge so the UI and Bot auto-compact don't see stale pre-compaction context usage.
        if last_post.is_none() {
            agy.context_tokens = None;
            em.context(0.0);
        }
    } else if let Some(m) = manual_started {
        let duration_ms = u64::try_from((now_ms() - m.started).max(0)).ok();
        em.event(EventBody::Compact {
            phase: "failed".into(),
            trigger: Some("manual".into()),
            pre_tokens: m.pre_tokens,
            post_tokens: None,
            duration_ms,
        });
    }
}

/// Antigravity: the models are the values of its `model` option; `availableModels` lists every model+level pair
/// (`claude-opus-5-5-high`), which gives each model's thinking levels. A model without levels is listed as itself
pub fn antigravity_models(r: &Value) -> Vec<ModelOption> {
    const LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
    let variants = listed_models(r);
    let mut models: Vec<ModelOption> = r["configOptions"].as_array().into_iter().flatten()
        .filter(|o| o["id"] == "model")
        .flat_map(|o| o["options"].as_array().into_iter().flatten())
        .filter_map(|v| {
            let id = v["value"].as_str()?.to_string();
            let mut efforts: Vec<String> = LEVELS.iter()
                .filter(|l| variants.iter().any(|m| m.id.strip_prefix(id.as_str()).and_then(|t| t.strip_prefix('-')) == Some(**l)))
                .map(|l| l.to_string())
                .collect();
            if efforts.len() < 2 { efforts.clear(); }
            Some(ModelOption {
                name: v["name"].as_str().unwrap_or(&id).to_string(),
                description: String::new(),
                resolved: String::new(),
                default_effort: if efforts.iter().any(|e| e == "medium") { "medium".into() } else { String::new() },
                efforts,
                id,
            })
        })
        .collect();
    if models.is_empty() { models = variants; }
    models
}

/// Antigravity reports a used-up quota as the turn's only reply, "⚠ Individual quota reached. … Resets in 4h9m8s.",
/// and ends the turn normally. Returns the time until the reset in ms
pub(super) fn antigravity_limit(text: &str) -> Option<i64> {
    if !text.to_lowercase().contains("quota reached") {
        return None;
    }
    let rest = &text[text.find("Resets in ")? + "Resets in ".len()..];
    let (mut total, mut n, mut any) = (0i64, 0i64, false);
    for c in rest.chars() {
        match c {
            '0'..='9' => n = n * 10 + c.to_digit(10).unwrap() as i64,
            'd' | 'h' | 'm' | 's' => {
                total += n * match c { 'd' => 86_400_000, 'h' => 3_600_000, 'm' => 60_000, _ => 1000 };
                n = 0;
                any = true;
            }
            _ => break,
        }
    }
    any.then_some(total)
}


/// Antigravity's run_command result: "Created At: …\nCompleted At: …\nCommand exited with code N.\n\nCommand output:\n…".
/// Keep only the output, plus an "exit code: N" line when N isn't 0 (the frontend marks the call failed from it)
pub(super) fn antigravity_command_text(t: &str) -> Option<String> {
    if !t.starts_with("Created At:") {
        return None;
    }
    antigravity_command_body(t)
}

/// The "Command exited with code N.\n\nCommand output:\n…" part, also used for background command results
pub(super) fn antigravity_command_body(t: &str) -> Option<String> {
    let code = t.split_once("Command exited with code ")?.1.split(['.', '\n']).next()?.trim();
    let mut out = t.split_once("Command output:\n").map(|(_, o)| o.replace("\r\n", "\n").trim_end().to_string()).unwrap_or_default();
    if code != "0" {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("exit code: {code}"));
    }
    Some(out)
}

pub(super) fn agy_brain_dir() -> std::path::PathBuf {
    crate::paths::home().join(".gemini").join("antigravity-cli").join("brain")
}

/// `brain/<id>/.system_generated/logs/transcript_full.jsonl` (or the compact one); None for ids that aren't a plain name
pub(super) fn agy_transcript_path(brain_dir: &std::path::Path, conv_id: &str) -> Option<std::path::PathBuf> {
    if conv_id.is_empty() || conv_id.contains(['/', '\\']) || conv_id.contains("..") {
        return None;
    }
    let logs_dir = brain_dir.join(conv_id).join(".system_generated").join("logs");
    let full = logs_dir.join("transcript_full.jsonl");
    if full.is_file() {
        return Some(full);
    }
    let compact = logs_dir.join("transcript.jsonl");
    compact.is_file().then_some(compact)
}

pub(super) fn parse_agy_steps_from_bytes(raw: &[u8]) -> (Vec<Value>, usize, usize) {
    let mut steps = Vec::new();
    let mut settled_steps = 0usize;
    let mut settled_byte_end = 0usize;
    let mut all_settled_so_far = true;
    let mut pos = 0usize;

    while pos < raw.len() {
        let rel_nl = raw[pos..].iter().position(|&b| b == b'\n');
        let (line_end, next_pos, had_newline) = match rel_nl {
            Some(i) => (pos + i, pos + i + 1, true),
            None => (raw.len(), raw.len(), false),
        };
        let mut line = &raw[pos..line_end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        pos = next_pos;
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(val) => {
                if all_settled_so_far && had_newline && agy_step_settled(&val) {
                    settled_steps += 1;
                    settled_byte_end = next_pos;
                } else {
                    all_settled_so_far = false;
                }
                steps.push(val);
            }
            Err(_) => {
                all_settled_so_far = false;
            }
        }
    }

    (steps, settled_steps, settled_byte_end)
}

pub(super) fn read_agy_transcript_steps(brain_dir: &std::path::Path, conv_id: &str) -> Vec<Value> {
    agy_transcript_path(brain_dir, conv_id)
        .and_then(|p| std::fs::read(p).ok())
        .map(|raw| parse_agy_steps_from_bytes(&raw).0)
        .unwrap_or_default()
}

/// Number of steps (one per line) without parsing them: transcripts of long sessions run to megabytes
pub(super) fn count_agy_transcript_steps(brain_dir: &std::path::Path, conv_id: &str) -> usize {
    agy_transcript_path(brain_dir, conv_id)
        .and_then(|p| std::fs::read(p).ok())
        .map(|raw| raw.split(|b| *b == b'\n').filter(|l| l.iter().any(|b| !b.is_ascii_whitespace())).count())
        .unwrap_or(0)
}

pub(super) fn agy_transcript_stamp(brain_dir: &std::path::Path, conv_id: &str) -> Option<(u64, std::time::SystemTime)> {
    let path = agy_transcript_path(brain_dir, conv_id)?;
    std::fs::metadata(&path)
        .ok()
        .map(|m| (m.len(), m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH)))
}

#[derive(Debug, Clone, Default)]
pub(super) struct AgyTranscriptCursor {
    pub(super) path: Option<PathBuf>,
    pub(super) stamp: Option<(u64, std::time::SystemTime)>,
    pub(super) settled_steps: usize,
    pub(super) settled_offset: u64,
    pub(super) prefix_head: Vec<u8>,
    pub(super) prefix_tail: Vec<u8>,
    /// True when steps have not been loaded for `stamp` (e.g. after `seed_stamp()`), requiring a full parse.
    pub(super) force_full: bool,
}

#[derive(Debug)]
pub(super) enum AgyTranscriptDelta {
    Unchanged,
    Incremental {
        path: PathBuf,
        base_stamp: Option<(u64, std::time::SystemTime)>,
        stamp: (u64, std::time::SystemTime),
        keep_settled: usize,
        tail_steps: Vec<Value>,
        settled_steps: usize,
        settled_offset: u64,
        prefix_head: Vec<u8>,
        prefix_tail: Vec<u8>,
    },
    Full {
        path: PathBuf,
        base_stamp: Option<(u64, std::time::SystemTime)>,
        stamp: (u64, std::time::SystemTime),
        steps: Vec<Value>,
        settled_steps: usize,
        settled_offset: u64,
        prefix_head: Vec<u8>,
        prefix_tail: Vec<u8>,
    },
}

pub(super) const AGY_PREFIX_ANCHOR_BYTES: usize = 256;

pub(super) fn compute_agy_transcript_delta(
    cursor: &AgyTranscriptCursor,
    brain_dir: &std::path::Path,
    conv_id: &str,
) -> AgyTranscriptDelta {
    use std::io::{Read, Seek, SeekFrom};

    let Some(path) = agy_transcript_path(brain_dir, conv_id) else {
        return AgyTranscriptDelta::Unchanged;
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return AgyTranscriptDelta::Unchanged;
    };
    let stamp = (meta.len(), meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH));
    if !cursor.force_full && cursor.path.as_deref() == Some(path.as_path()) && cursor.stamp == Some(stamp) {
        return AgyTranscriptDelta::Unchanged;
    }

    if !cursor.force_full
        && cursor.path.as_deref() == Some(path.as_path())
        && cursor.settled_steps > 0
        && cursor.settled_offset > 0
        && meta.len() >= cursor.settled_offset
        && !cursor.prefix_head.is_empty()
        && !cursor.prefix_tail.is_empty()
        && cursor.settled_offset >= cursor.prefix_head.len() as u64
        && cursor.settled_offset >= cursor.prefix_tail.len() as u64
    {
        if let Ok(mut file) = std::fs::File::open(&path) {
            let mut head_chk = vec![0u8; cursor.prefix_head.len()];
            let mut tail_chk = vec![0u8; cursor.prefix_tail.len()];
            let boundary_ok = file.read_exact(&mut head_chk).is_ok()
                && head_chk == cursor.prefix_head
                && file
                    .seek(SeekFrom::Start(cursor.settled_offset - cursor.prefix_tail.len() as u64))
                    .is_ok()
                && file.read_exact(&mut tail_chk).is_ok()
                && tail_chk == cursor.prefix_tail;
            if boundary_ok {
                let mut tail_buf = Vec::new();
                if file.read_to_end(&mut tail_buf).is_ok() {
                    let (tail_steps, tail_settled_count, tail_settled_end) =
                        parse_agy_steps_from_bytes(&tail_buf);
                    let settled_steps = cursor.settled_steps + tail_settled_count;
                    let settled_offset = cursor.settled_offset + tail_settled_end as u64;
                    let mut prefix_head = cursor.prefix_head.clone();
                    if tail_settled_end > 0 && prefix_head.len() < AGY_PREFIX_ANCHOR_BYTES {
                        let need = AGY_PREFIX_ANCHOR_BYTES - prefix_head.len();
                        let take = need.min(tail_settled_end);
                        prefix_head.extend_from_slice(&tail_buf[..take]);
                    }
                    let prefix_tail = if tail_settled_end >= AGY_PREFIX_ANCHOR_BYTES {
                        tail_buf[tail_settled_end - AGY_PREFIX_ANCHOR_BYTES..tail_settled_end].to_vec()
                    } else if tail_settled_end > 0 {
                        let keep = AGY_PREFIX_ANCHOR_BYTES - tail_settled_end;
                        let prev = &cursor.prefix_tail[cursor.prefix_tail.len().saturating_sub(keep)..];
                        let mut combined = Vec::with_capacity(prev.len() + tail_settled_end);
                        combined.extend_from_slice(prev);
                        combined.extend_from_slice(&tail_buf[..tail_settled_end]);
                        combined
                    } else {
                        cursor.prefix_tail.clone()
                    };
                    return AgyTranscriptDelta::Incremental {
                        path,
                        base_stamp: cursor.stamp,
                        stamp,
                        keep_settled: cursor.settled_steps,
                        tail_steps,
                        settled_steps,
                        settled_offset,
                        prefix_head,
                        prefix_tail,
                    };
                }
            }
        }
    }

    let Ok(raw) = std::fs::read(&path) else {
        return AgyTranscriptDelta::Unchanged;
    };
    let (steps, settled_steps, settled_end) = parse_agy_steps_from_bytes(&raw);
    let prefix_head = raw[..settled_end.min(AGY_PREFIX_ANCHOR_BYTES)].to_vec();
    let tail_start = settled_end.saturating_sub(AGY_PREFIX_ANCHOR_BYTES);
    let prefix_tail = raw[tail_start..settled_end].to_vec();
    AgyTranscriptDelta::Full {
        path,
        base_stamp: cursor.stamp,
        stamp,
        steps,
        settled_steps,
        settled_offset: settled_end as u64,
        prefix_head,
        prefix_tail,
    }
}

/// One transcript, incrementally parsed from its last settled byte boundary when size or mtime changes
#[derive(Debug, Clone, Default)]
pub(super) struct AgyTranscript {
    pub(super) path: Option<PathBuf>,
    pub(super) stamp: Option<(u64, std::time::SystemTime)>,
    pub(super) steps: std::sync::Arc<Vec<Value>>,
    pub(super) settled_steps: usize,
    pub(super) settled_offset: u64,
    pub(super) prefix_head: Vec<u8>,
    pub(super) prefix_tail: Vec<u8>,
    /// True after `seed_stamp()`: `path`/`stamp` hold an idle change-detection baseline without loaded steps for that stamp.
    pub(super) seeded: bool,
    /// When the file last changed, for spotting a subagent that stopped moving
    pub(super) changed_at: Option<tokio::time::Instant>,
}

impl AgyTranscript {
    pub(super) fn seed_stamp(&mut self, brain_dir: &std::path::Path, conv_id: &str) {
        self.path = agy_transcript_path(brain_dir, conv_id);
        self.stamp = agy_transcript_stamp(brain_dir, conv_id);
        self.steps = std::sync::Arc::default();
        self.settled_steps = 0;
        self.settled_offset = 0;
        self.prefix_head.clear();
        self.prefix_tail.clear();
        self.seeded = self.stamp.is_some();
    }

    pub(super) fn idle_cursor(&self) -> AgyTranscriptCursor {
        AgyTranscriptCursor {
            path: self.path.clone(),
            stamp: self.stamp,
            settled_steps: self.settled_steps,
            settled_offset: self.settled_offset,
            prefix_head: self.prefix_head.clone(),
            prefix_tail: self.prefix_tail.clone(),
            force_full: false,
        }
    }

    pub(super) fn loaded_cursor(&self) -> AgyTranscriptCursor {
        AgyTranscriptCursor {
            path: self.path.clone(),
            stamp: self.stamp,
            settled_steps: self.settled_steps,
            settled_offset: self.settled_offset,
            prefix_head: self.prefix_head.clone(),
            prefix_tail: self.prefix_tail.clone(),
            force_full: self.seeded,
        }
    }

    #[cfg(test)]
    pub(super) fn cursor(&self) -> AgyTranscriptCursor {
        self.loaded_cursor()
    }

    pub(super) fn apply_delta(&mut self, delta: AgyTranscriptDelta, now: tokio::time::Instant) -> bool {
        match delta {
            AgyTranscriptDelta::Unchanged => {
                self.changed_at.get_or_insert(now);
                false
            }
            AgyTranscriptDelta::Incremental {
                path,
                base_stamp,
                stamp,
                keep_settled,
                tail_steps,
                settled_steps,
                settled_offset,
                prefix_head,
                prefix_tail,
            } => {
                if self.seeded
                    || self.stamp != base_stamp
                    || self.settled_steps != keep_settled
                    || keep_settled > self.steps.len()
                {
                    return false;
                }
                let steps = std::sync::Arc::make_mut(&mut self.steps);
                steps.truncate(keep_settled);
                steps.extend(tail_steps);
                self.path = Some(path);
                self.stamp = Some(stamp);
                self.settled_steps = settled_steps;
                self.settled_offset = settled_offset;
                self.prefix_head = prefix_head;
                self.prefix_tail = prefix_tail;
                self.changed_at = Some(now);
                self.seeded = false;
                true
            }
            AgyTranscriptDelta::Full {
                path,
                base_stamp,
                stamp,
                steps,
                settled_steps,
                settled_offset,
                prefix_head,
                prefix_tail,
            } => {
                if self.stamp != base_stamp {
                    return false;
                }
                self.steps = std::sync::Arc::new(steps);
                self.path = Some(path);
                self.stamp = Some(stamp);
                self.settled_steps = settled_steps;
                self.settled_offset = settled_offset;
                self.prefix_head = prefix_head;
                self.prefix_tail = prefix_tail;
                self.changed_at = Some(now);
                self.seeded = false;
                true
            }
        }
    }

    /// Apply a computed delta and return `(changed, accepted)`.
    /// `accepted` is false when a stale `Incremental`/`Full` delta was rejected or `Unchanged` arrived for a seeded transcript.
    pub(super) fn apply_delta_checked(
        &mut self,
        delta: AgyTranscriptDelta,
        now: tokio::time::Instant,
    ) -> (bool, bool) {
        let unchanged = matches!(delta, AgyTranscriptDelta::Unchanged);
        let changed = self.apply_delta(delta, now);
        let accepted = changed || (unchanged && !self.seeded);
        (changed, accepted)
    }

    #[cfg(test)]
    pub(super) fn has_changed(&self, brain_dir: &std::path::Path, conv_id: &str) -> bool {
        let path = agy_transcript_path(brain_dir, conv_id);
        let stamp = agy_transcript_stamp(brain_dir, conv_id);
        stamp.is_some() && (path != self.path || stamp != self.stamp)
    }

    pub(super) fn refresh(&mut self, brain_dir: &std::path::Path, conv_id: &str) -> std::sync::Arc<Vec<Value>> {
        let now = tokio::time::Instant::now();
        let delta = compute_agy_transcript_delta(&self.loaded_cursor(), brain_dir, conv_id);
        self.apply_delta(delta, now);
        self.changed_at.get_or_insert(now);
        self.steps.clone()
    }
}

pub(super) fn mark_agy_prompt_error(agy: &mut AgyState, st: &State, brain_dir: &std::path::Path) {
    if !agy.enabled {
        return;
    }
    if let Some(sid) = st.session_id.as_deref() {
        agy.parent_transcript.seed_stamp(brain_dir, sid);
        agy.wake_from = agy.wake_from.max(count_agy_transcript_steps(brain_dir, sid));
    }
    agy.pending_flush = None;
}

pub(super) fn agy_recipient(v: &Value) -> Option<&str> {
    v["Recipient"]
        .as_str()
        .or_else(|| v["recipient"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn is_agy_bg_tool(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "run_command" | "run_workflow" | "schedule")
}

pub(super) fn is_agy_manage_task_tool(name: &str) -> bool {
    name.eq_ignore_ascii_case("manage_task")
}

pub(super) fn is_agy_spawn_tool(name: &str, input: &Value) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "invoke_subagent" || (lower == "swarm" && input["action"].as_str() == Some("add"))
}

pub(super) fn is_agy_subagent_tool(name: &str, input: &Value) -> bool {
    is_agy_spawn_tool(name, input)
        || (name.eq_ignore_ascii_case("send_message") && agy_recipient(input).is_some())
}

pub(super) fn is_agy_system(step: &Value) -> bool {
    step["type"].as_str() == Some("SYSTEM_MESSAGE") || step["source"].as_str() == Some("SYSTEM")
}

/// A SYSTEM_MESSAGE that wakes the parent: a report from a subagent or a background task. agy's own notices
/// have no sender, or use `sender=system`, and arrive inside a prompt turn without waking the parent.
pub(super) fn is_agy_wakeup(step: &Value) -> bool {
    is_agy_system(step) && {
        let content = step["content"].as_str().unwrap_or("");
        content.contains("<SYSTEM_MESSAGE>")
            && extract_system_sender(content).is_some_and(|sender| sender != "system")
    }
}

pub(super) fn is_agy_low_priority_system(step: &Value) -> bool {
    step["content"].as_str().is_some_and(|c| c.contains("priority=MESSAGE_PRIORITY_LOW"))
}

pub(super) fn is_agy_final_reply(step: &Value) -> bool {
    step["type"].as_str() == Some("PLANNER_RESPONSE")
        && step["status"].as_str() == Some("DONE")
        && step["tool_calls"].as_array().is_none_or(|a| a.is_empty())
}

pub(super) const AGY_PROMPT_FLUSH_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, Clone)]
pub(super) struct AgyPendingPromptFlush {
    pub(super) pre_turn_steps: usize,
    pub(super) reply_from: usize,
    pub(super) reply: String,
    pub(super) finished_at: tokio::time::Instant,
    pub(super) needs_usage: bool,
    pub(super) emitted_usage_steps: HashSet<usize>,
}

pub(super) fn flush_agy_pending_usage(
    pf: &mut AgyPendingPromptFlush,
    steps: &[Value],
    end: usize,
) -> Option<Usage> {
    if !pf.needs_usage {
        return None;
    }
    let mut sum = Usage::default();
    let mut any = false;
    for (idx, step) in steps
        .iter()
        .enumerate()
        .take(end.min(steps.len()))
        .skip(pf.pre_turn_steps)
    {
        if !pf.emitted_usage_steps.contains(&idx) {
            if let Some(u) = agy_step_usage(step) {
                pf.emitted_usage_steps.insert(idx);
                sum.add(&u);
                any = true;
            }
        }
    }
    any.then_some(sum)
}

pub(super) fn find_agy_prompt_reply(steps: &[Value], pre_prompt: usize, reply: &str) -> Option<usize> {
    let reply = reply.trim();
    if reply.is_empty() {
        return None;
    }
    steps
        .iter()
        .enumerate()
        .skip(pre_prompt)
        .find(|(_, step)| {
            is_agy_final_reply(step) && step["content"].as_str().is_some_and(|text| text.trim() == reply)
        })
        .map(|(index, _)| index + 1)
}

pub(super) fn agy_prompt_boundary(steps: &[Value], pre_prompt: usize, reply: &str) -> usize {
    // A wakeup can already be on disk when the prompt RPC returns. Anchor to the reply actually
    // streamed by the prompt whenever it is present, rather than skipping that wakeup.
    if let Some(boundary) = find_agy_prompt_reply(steps, pre_prompt, reply) {
        return boundary;
    }
    // For tool-only turns (empty reply), preserve any trailing wakeup SYSTEM_MESSAGE(s) already on disk.
    if let Some(first_trailing_wake) = steps
        .iter()
        .enumerate()
        .skip(pre_prompt)
        .rev()
        .take_while(|(_, step)| is_agy_wakeup(step))
        .last()
        .map(|(idx, _)| idx)
    {
        return first_trailing_wake;
    }
    steps.len().max(pre_prompt)
}

#[derive(Debug, Clone)]
pub(super) enum AgyPendingReplyEntry {
    /// A live `Seg::Agent` reply flushed via ACP.
    Text(String),
    /// A mid-turn steer `USER_INPUT` boundary inserted by `send_mid_turn_steer`.
    Steer(String),
}

fn strip_leading_agy_warnings(text: &str) -> &str {
    let mut rem = text.trim();
    while let Some(after) = strip_agy_warning_banner(rem) {
        rem = after.trim_start();
    }
    rem
}

fn step_anchors_flushed_reply(step: &Value, stripped_reply: &str) -> bool {
    if !agy_step_settled(step) || stripped_reply.is_empty() {
        return false;
    }
    match step["type"].as_str().unwrap_or("") {
        "PLANNER_RESPONSE" if step["tool_calls"].as_array().is_none_or(|a| a.is_empty()) => {
            step["content"].as_str().map(str::trim).is_some_and(|c| {
                !c.is_empty()
                    && (c == stripped_reply
                        || stripped_reply.ends_with(c)
                        || c.ends_with(stripped_reply))
            })
        }
        "ERROR_MESSAGE" => {
            let raw = step["content"].as_str().map(str::trim).unwrap_or("");
            let clean = raw.strip_prefix("Error:").map(str::trim).unwrap_or(raw);
            !clean.is_empty() && (raw == stripped_reply || clean == stripped_reply)
        }
        _ => false,
    }
}

pub(super) fn record_agy_prompt_end(agy: &mut AgyState, steps: &[Value]) {
    let cursor = advance_flushed_reply_cursor(agy, steps);
    let reply_trimmed = agy.last_reply.trim();
    if !reply_trimmed.is_empty() {
        let stripped_reply = strip_leading_agy_warnings(reply_trimmed);
        let already_anchored = agy.pending_flushed_replies.is_empty()
            && (stripped_reply.is_empty()
                || (cursor > agy.pre_turn_steps
                    && steps
                        .get(cursor - 1)
                        .is_some_and(|step| step_anchors_flushed_reply(step, stripped_reply))));
        if already_anchored {
            agy.wake_from = cursor;
            agy.pending_flush = None;
        } else if let Some(boundary) = find_agy_prompt_reply(steps, cursor, stripped_reply) {
            agy.wake_from = boundary.max(cursor);
            agy.pending_flush = None;
        } else {
            agy.wake_from = agy_prompt_boundary(steps, cursor, stripped_reply).max(cursor);
            agy.pending_flush = Some(AgyPendingPromptFlush {
                pre_turn_steps: agy.pre_turn_steps,
                reply_from: cursor,
                reply: stripped_reply.to_string(),
                finished_at: tokio::time::Instant::now(),
                needs_usage: false,
                emitted_usage_steps: HashSet::new(),
            });
        }
    } else {
        agy.wake_from = agy_prompt_boundary(steps, cursor, "").max(cursor);
        if steps.len() <= agy.pre_turn_steps {
            agy.pending_flush = Some(AgyPendingPromptFlush {
                pre_turn_steps: agy.pre_turn_steps,
                reply_from: cursor,
                reply: String::new(),
                finished_at: tokio::time::Instant::now(),
                needs_usage: false,
                emitted_usage_steps: HashSet::new(),
            });
        } else {
            agy.pending_flush = None;
        }
    }
    agy.last_streamed_steps = agy.wake_from;
}

fn finish_prompt_flush(
    pending: &mut Option<AgyPendingPromptFlush>,
    steps: &[Value],
    wake_from: &mut usize,
    last_streamed: Option<&mut usize>,
    usage_end: usize,
    commit_idx: Option<usize>,
) -> (bool, Option<Usage>) {
    let late = pending
        .as_mut()
        .and_then(|pf| flush_agy_pending_usage(pf, steps, usage_end));
    if let Some(idx) = commit_idx {
        *wake_from = (*wake_from).max(idx);
        if let Some(ls) = last_streamed {
            *ls = (*ls).max(idx);
        }
    }
    *pending = None;
    (false, late)
}

/// Reconcile a finished prompt whose transcript steps flushed after `session/prompt` returned.
/// Returns `(still_waiting, late_usage)` where `still_waiting` stays `true` while awaiting the
/// prompt's own steps so idle/watch polling does not treat them as a detached wakeup.
pub(super) fn reconcile_agy_prompt_flush(
    pending: &mut Option<AgyPendingPromptFlush>,
    steps: &[Value],
    wake_from: &mut usize,
    last_streamed: Option<&mut usize>,
) -> (bool, Option<Usage>) {
    let Some(pf) = pending.as_ref().cloned() else {
        return (false, None);
    };

    let reply_from = pf.reply_from.max(pf.pre_turn_steps);
    if !pf.reply.is_empty() {
        if let Some(boundary) = find_agy_prompt_reply(steps, reply_from, &pf.reply) {
            return finish_prompt_flush(pending, steps, wake_from, last_streamed, boundary, Some(boundary));
        }
        if let Some((u_idx, _)) = steps
            .iter()
            .enumerate()
            .skip(pf.pre_turn_steps)
            .find(|(_, s)| s["type"].as_str() == Some("USER_INPUT"))
        {
            let scan = (u_idx + 1).max(reply_from);
            let wakeup_limit = steps
                .iter()
                .enumerate()
                .skip(scan)
                .find(|(_, s)| is_agy_wakeup(s))
                .map(|(idx, _)| idx)
                .unwrap_or(steps.len());
            if let Some((f_idx, _)) = steps[..wakeup_limit]
                .iter()
                .enumerate()
                .skip(scan)
                .find(|(_, s)| is_agy_final_reply(s))
            {
                let boundary = f_idx + 1;
                return finish_prompt_flush(pending, steps, wake_from, last_streamed, boundary, Some(boundary));
            }
        }
    } else if let Some((u_idx, _)) = steps
        .iter()
        .enumerate()
        .skip(pf.pre_turn_steps)
        .find(|(_, s)| s["type"].as_str() == Some("USER_INPUT"))
    {
        if let Some((w_idx, _)) = steps
            .iter()
            .enumerate()
            .skip(u_idx + 1)
            .find(|(_, s)| is_agy_wakeup(s))
        {
            return finish_prompt_flush(pending, steps, wake_from, last_streamed, w_idx, Some(w_idx));
        }
        if steps.len() > u_idx + 1
            && steps[u_idx..].iter().all(agy_step_settled)
            && !steps.last().is_some_and(|s| {
                s["type"].as_str() == Some("PLANNER_RESPONSE")
                    && s["tool_calls"].as_array().is_some_and(|a| !a.is_empty())
            })
        {
            let boundary = steps.len();
            return finish_prompt_flush(pending, steps, wake_from, last_streamed, boundary, Some(boundary));
        }
    }

    if pf.finished_at.elapsed() >= AGY_PROMPT_FLUSH_GRACE {
        let usage_end = (*wake_from).min(steps.len());
        return finish_prompt_flush(pending, steps, wake_from, last_streamed, usage_end, None);
    }
    (true, None)
}

/// Newer agy sends parent updates outside session/prompt too. Use them to start or keep
/// the transcript watch alive. The watch owns these steps, including the final reply.
pub(super) fn agy_detached_update(
    agy: &mut AgyState,
    st: &mut State,
    params: &Value,
    brain_dir: impl FnOnce() -> PathBuf,
) -> bool {
    if !agy.enabled || st.prompting || st.loading {
        return false;
    }
    let Some(sid) = st.session_id.as_deref() else { return false };
    if params["sessionId"].as_str().is_some_and(|id| id != sid) {
        return true;
    }
    let update = &params["update"];
    match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk" | "agent_thought_chunk") => {
            if content_text(&update["content"]).is_empty() {
                return true;
            }
        }
        Some("tool_call" | "tool_call_update") => {
            let Some(id) = update["toolCallId"].as_str() else { return true };
            if st.tools.get(id).is_some_and(|tool| !tool.detached_watch) {
                // The watch will publish the real result for asynchronous calls it took over.
                return agy.watch.as_ref().is_some_and(|watch| {
                    watch.pending_calls.contains_key(id)
                        || watch.open_bg_calls.iter().any(|(call, _)| call == id)
                        || watch.bg_tasks.iter().any(|task| task.tc_id.as_deref() == Some(id))
                });
            }
            let tool = st.tools.entry(id.to_string()).or_default();
            tool.detached_watch = true;
            // Keep the metadata for permission and elicitation requests that refer to this id.
            if let Some(title) = update["title"].as_str() {
                tool.title = title.to_string();
            }
            if let Some(kind) = update["kind"].as_str().filter(|k| !k.is_empty()) {
                tool.kind = kind.to_string();
            }
            if tool.name.is_empty() {
                tool.name = meta_tool_name(update)
                    .or(update["name"].as_str())
                    .or(update["kind"].as_str())
                    .unwrap_or("tool")
                    .to_string();
            }
            if !update["rawInput"].is_null() {
                tool.input = update["rawInput"].clone();
            }
        }
        _ => return false,
    }
    note_agy_detached_activity(agy, st, brain_dir);
    true
}

pub(super) fn agy_detached_permission(agy: &mut AgyState, st: &mut State, params: &Value) {
    if agy.enabled && !st.prompting && !st.loading
        && params["sessionId"].as_str().is_none_or(|sid| st.session_id.as_deref() == Some(sid))
    {
        if let Some(watch) = note_agy_detached_activity(agy, st, agy_brain_dir) {
            // The permission event itself puts the session in WaitingPermission.
            watch.reopened = true;
        }
    }
}

pub(super) fn note_agy_detached_activity<'a>(
    agy: &'a mut AgyState,
    st: &State,
    brain_dir: impl FnOnce() -> PathBuf,
) -> Option<&'a mut AgyWatch> {
    let sid = st.session_id.as_deref()?;
    if agy.watch.is_none() {
        let mut watch = AgyWatch::new(
            sid.to_string(), brain_dir(), agy.wake_from, agy.wake_from, None,
            std::mem::take(&mut agy.pending_calls), std::mem::take(&mut agy.send_baselines),
            st.perm != "bypass",
        )
        .with_open_bg_calls(std::mem::take(&mut agy.open_bg_calls))
        .with_pending_flush(agy.pending_flush.take());
        watch.adopt(std::mem::take(&mut agy.carry));
        watch.adopt_bg(std::mem::take(&mut agy.bg_tasks), std::mem::take(&mut agy.seen_system_steps));
        watch.detached = true;
        agy.install_watch(watch);
    }
    let watch = agy.watch.as_mut()?;
    watch.last_acp_activity = Some(tokio::time::Instant::now());
    Some(watch)
}

/// A step that won't change any more. A background command stays a RUNNING GENERIC step for good (its output comes
/// later as a SYSTEM_MESSAGE), so it counts as settled too
pub(super) fn agy_step_settled(step: &Value) -> bool {
    match step["status"].as_str() {
        Some("DONE" | "ERROR" | "INVALID") => true,
        Some("RUNNING") => step["type"].as_str() == Some("GENERIC") && agy_background_task(step["content"].as_str().unwrap_or("")).is_some(),
        _ => false,
    }
}

fn is_valid_agy_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
}

/// "Tool is running as a background task with task id: <conv>/task-2"
pub(super) fn agy_background_task(content: &str) -> Option<&str> {
    for raw in content.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() || line.starts_with("Created At:") {
            continue;
        }
        let rest = line.strip_prefix("Tool is running as a background task with task id: ")?;
        let id = rest.trim();
        return is_valid_agy_task_id(id).then_some(id);
    }
    None
}

pub(super) fn uri_to_path(uri: &str) -> String {
    let s = uri.trim();
    if let Some(rest) = s.strip_prefix("file:///") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
        return format!("/{rest}");
    }
    s.strip_prefix("file://").unwrap_or(s).to_string()
}

pub(super) fn arg_str(v: &Value) -> Option<String> {
    let s = v.as_str()?.trim();
    let s = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')).unwrap_or(s).trim();
    (!s.is_empty()).then(|| s.to_string())
}

pub(super) fn arg_bool(v: &Value) -> bool {
    v.as_bool() == Some(true) || matches!(arg_str(v).as_deref(), Some("true"))
}

#[derive(Debug, Clone)]
pub(super) struct AgyBgParsed {
    pub(super) id: String,
    pub(super) description: String,
    pub(super) output_file: Option<String>,
}

pub(super) fn parse_agy_bg_task(content: &str) -> Option<AgyBgParsed> {
    // `agy_background_task` already rejects `Completed At:` headers while allowing `"Completed At:"` inside `Log output:`.
    let id = agy_background_task(content)?.to_string();
    let description = content
        .split_once("Task Description: ")
        .map(|(_, rest)| {
            let end = [
                "\nTask logs are available at:",
                "\nLog output:",
                "\nYOU MUST TAKE ",
            ]
            .iter()
            .filter_map(|m| rest.find(m))
            .min()
            .unwrap_or(rest.len());
            crate::util::truncate(rest[..end].trim(), 200)
        })
        .unwrap_or_default();
    let output_file = content
        .split_once("Task logs are available at: ")
        .and_then(|(_, rest)| rest.lines().next())
        .map(uri_to_path)
        .filter(|s| !s.is_empty());
    Some(AgyBgParsed { id, description, output_file })
}

pub(super) fn agy_bg_meta(tool_name: &str, args: &Value, parsed_desc: &str) -> (String, bool, Option<String>, String) {
    match tool_name.to_ascii_lowercase().as_str() {
        "run_command" => {
            let desc = arg_str(&args["toolSummary"])
                .or_else(|| (!parsed_desc.is_empty()).then(|| parsed_desc.to_string()))
                .or_else(|| arg_str(&args["CommandLine"]))
                .unwrap_or_default();
            ("local_bash".into(), arg_bool(&args["IsDaemon"]), None, crate::util::truncate(&desc, 200))
        }
        "run_workflow" => {
            let desc = arg_str(&args["Description"])
                .or_else(|| (!parsed_desc.is_empty()).then(|| parsed_desc.to_string()))
                .unwrap_or_default();
            ("workflow".into(), false, None, crate::util::truncate(&desc, 200))
        }
        "schedule" => {
            let is_daemon = arg_bool(&args["IsDaemon"]) || arg_str(&args["CronExpression"]).is_some();
            let timer_cond = arg_str(&args["TimerCondition"]).filter(|s| s != "never");
            let desc = if !parsed_desc.is_empty() {
                parsed_desc.to_string()
            } else {
                arg_str(&args["Prompt"]).unwrap_or_default()
            };
            ("timer".into(), is_daemon, timer_cond, crate::util::truncate(&desc, 200))
        }
        _ => {
            let is_cron = parsed_desc.starts_with("Cron:");
            let kind = if is_cron || parsed_desc.starts_with("Timer:") {
                "timer"
            } else {
                "local_bash"
            };
            (kind.into(), is_cron, None, crate::util::truncate(parsed_desc, 200))
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum AgyTaskNotice {
    Finished { id: String, output: String, is_error: bool },
    Canceled { id: String, output: String },
    Message { sender: String, output: String },
}

pub(super) fn extract_task_result_body(rest: &str) -> String {
    let result = rest.split("\n\nLog: ").next().unwrap_or(rest);
    let result = result.split("\nLog: ").next().unwrap_or(result);
    let result = result.split("</SYSTEM_MESSAGE>").next().unwrap_or(result).trim();
    antigravity_command_body(result).unwrap_or_else(|| result.replace("\r\n", "\n"))
}

pub(super) fn extract_system_sender(content: &str) -> Option<&str> {
    let rest = content.split_once("sender=")?.1;
    rest.split_whitespace().next().filter(|s| !s.is_empty())
}

pub(super) fn agy_task_notice(content: &str) -> Option<AgyTaskNotice> {
    let msg_body = extract_system_message_content(content);
    let body = msg_body.as_deref().unwrap_or_else(|| content.trim());
    if let Some(rest) = body.strip_prefix("Task id \"") {
        if let Some((task, after)) = rest.split_once('"') {
            if is_valid_agy_task_id(task) {
                let trimmed_after = after.trim_start();
                if let Some(res_body) = trimmed_after.strip_prefix("finished with result:") {
                    let text = extract_task_result_body(res_body);
                    let is_error = text.contains("exit code: ");
                    return Some(AgyTaskNotice::Finished { id: task.to_string(), output: text, is_error });
                }
                if let Some(res_body) = trimmed_after
                    .strip_prefix("failed with result:")
                    .or_else(|| trimmed_after.strip_prefix("failed with error:"))
                {
                    let text = extract_task_result_body(res_body);
                    return Some(AgyTaskNotice::Finished { id: task.to_string(), output: text, is_error: true });
                }
                if let Some(res_body) = trimmed_after
                    .strip_prefix("was canceled with result:")
                    .or_else(|| trimmed_after.strip_prefix("was cancelled with result:"))
                {
                    let text = extract_task_result_body(res_body);
                    return Some(AgyTaskNotice::Canceled { id: task.to_string(), output: text });
                }
                if let Some(rest_canceled) = trimmed_after
                    .strip_prefix("was canceled")
                    .or_else(|| trimmed_after.strip_prefix("was cancelled"))
                {
                    if rest_canceled.is_empty() || rest_canceled.starts_with(|c: char| !c.is_ascii_alphanumeric()) {
                        return Some(AgyTaskNotice::Canceled {
                            id: task.to_string(),
                            output: "Tool execution was canceled".into(),
                        });
                    }
                }
                if let Some(rest_failed) = trimmed_after.strip_prefix("failed") {
                    if rest_failed.is_empty() || rest_failed.starts_with(|c: char| !c.is_ascii_alphanumeric()) {
                        let text = extract_task_result_body(rest_failed.trim_start_matches([':', '.']));
                        return Some(AgyTaskNotice::Finished {
                            id: task.to_string(),
                            output: if text.is_empty() { "Tool execution failed".into() } else { text },
                            is_error: true,
                        });
                    }
                }
            }
        }
    }
    let sender = extract_system_sender(content)?;
    let output = msg_body.unwrap_or_default();
    Some(AgyTaskNotice::Message { sender: sender.to_string(), output })
}

fn parse_agy_not_running_status(rest: &str, id: String) -> AgyTaskNotice {
    let status = rest
        .split_once("(status:")
        .and_then(|(_, after)| after.split(')').next())
        .map(str::trim)
        .unwrap_or("");
    if status.eq_ignore_ascii_case("CANCELLED") || status.eq_ignore_ascii_case("CANCELED") {
        AgyTaskNotice::Canceled {
            id,
            output: "Tool execution was canceled".into(),
        }
    } else if status.eq_ignore_ascii_case("ERROR") || status.eq_ignore_ascii_case("FAILED") {
        AgyTaskNotice::Finished {
            id,
            output: String::new(),
            is_error: true,
        }
    } else {
        AgyTaskNotice::Finished {
            id,
            output: String::new(),
            is_error: false,
        }
    }
}

/// Parse a `manage_task(Action="kill")` terminal result (transcript `GENERIC` step or ACP output).
/// Unlike `run_command`, cancelling a `schedule` task emits only `Task "<id>" cancelled.` with no
/// follow-up `SYSTEM_MESSAGE`.
pub(super) fn parse_agy_manage_task_terminal_text(
    step_status: &str,
    call: Option<(&str, &Value)>,
    content: &str,
) -> Option<AgyTaskNotice> {
    if !matches!(step_status, "DONE" | "ERROR") {
        return None;
    }
    if let Some((name, args)) = call {
        if !is_agy_manage_task_tool(name) {
            return None;
        }
        if let Some(action) = arg_str(&args["Action"]).or_else(|| arg_str(&args["action"])) {
            if !action.eq_ignore_ascii_case("kill") {
                return None;
            }
        }
    }
    let line = content
        .lines()
        .map(|l| l.trim_end_matches('\r').trim())
        .find(|l| !l.is_empty() && !l.starts_with("Created At:") && !l.starts_with("Completed At:"))?;

    if let Some(rest) = line.strip_prefix("Task \"") {
        let (id, after) = rest.split_once('"')?;
        if !is_valid_agy_task_id(id) {
            return None;
        }
        let after = after.trim();
        if after.eq_ignore_ascii_case("cancelled.")
            || after.eq_ignore_ascii_case("canceled.")
            || after.eq_ignore_ascii_case("cancelled")
            || after.eq_ignore_ascii_case("canceled")
        {
            return Some(AgyTaskNotice::Canceled {
                id: id.to_string(),
                output: "Tool execution was canceled".into(),
            });
        }
        if after.starts_with("is not running") {
            return Some(parse_agy_not_running_status(after, id.to_string()));
        }
    }

    let kill_rest = line
        .strip_prefix("Encountered error in step execution: ")
        .unwrap_or(line);
    if let Some(rest) = kill_rest.strip_prefix("cannot kill task \"") {
        let (id, after) = rest.split_once('"')?;
        if !is_valid_agy_task_id(id) {
            return None;
        }
        let after = after.trim_start_matches(':').trim();
        if after.starts_with("task is not running") {
            return Some(parse_agy_not_running_status(after, id.to_string()));
        }
    }

    None
}

pub(super) fn parse_agy_manage_task_terminal(
    step: &Value,
    call: Option<(&str, &Value)>,
) -> Option<AgyTaskNotice> {
    let status = step["status"].as_str()?;
    let content = step["content"].as_str()?;
    parse_agy_manage_task_terminal_text(status, call, content)
}

/// A SYSTEM_MESSAGE `Task id "<id>" finished with result:\n<result>\n\nLog: …`: the task id and its result text
#[cfg(test)]
pub(super) fn agy_task_finished(content: &str) -> Option<(&str, String)> {
    let rest = content.split_once("Task id \"")?.1;
    let (task, rest) = rest.split_once('"')?;
    let result = rest.split_once("finished with result:")?.1;
    Some((task, extract_task_result_body(result)))
}

/// Extract spawned subagent conversation IDs from `"Created the following subagent:\n{...}"` GENERIC step content
pub(crate) fn extract_created_subagent_ids(content: &str) -> Vec<String> {
    let mut offset = 0usize;
    let mut matched = false;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Created At:") || trimmed.starts_with("Completed At:") {
            offset += line.len();
            continue;
        }
        matched = trimmed.starts_with("Created the following subagent");
        break;
    }
    if !matched {
        return vec![];
    }
    let mut ids = vec![];
    let mut rest = &content[offset..];
    while let Some(pos) = rest.find("\"conversationId\"") {
        rest = &rest[pos + "\"conversationId\"".len()..];
        let Some(colon) = rest.find(':') else { break };
        rest = rest[colon + 1..].trim_start();
        let Some(after_quote) = rest.strip_prefix('"') else { continue };
        let Some(end_quote) = after_quote.find('"') else { break };
        let id = after_quote[..end_quote].trim();
        let valid = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if valid && !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
        rest = &after_quote[end_quote + 1..];
    }
    ids
}

/// Clean Antigravity transcript GENERIC tool outputs and append any generated media file paths
pub(super) fn clean_agy_generic_output(raw: &str, media: Option<&Vec<Value>>) -> String {
    let mut out = if let Some(cmd) = antigravity_command_text(raw) {
        cmd
    } else {
        let normalized = raw.replace("\r\n", "\n");
        let lines: Vec<&str> = normalized.lines().collect();
        let mut start = 0;
        while start < lines.len() && (lines[start].starts_with("Created At:") || lines[start].starts_with("Completed At:")) {
            start += 1;
        }
        lines[start..].join("\n").trim().to_string()
    };
    for m in media.into_iter().flatten() {
        if let Some(uri) = m["uri"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let clean_path = uri.strip_prefix("file://").unwrap_or(uri);
            if !out.contains(clean_path) && !out.contains(uri) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(clean_path);
            }
        }
    }
    out
}

pub(super) fn has_pending_agy_async_steps(steps: &[Value], pre_turn_steps: usize) -> bool {
    has_pending_agy_async_steps_with_stopped(steps, pre_turn_steps, &HashSet::new(), &HashSet::new())
}

pub(super) fn has_pending_agy_async_steps_with_stopped(
    steps: &[Value],
    pre_turn_steps: usize,
    stopped_subs: &HashSet<String>,
    stopped_bg: &HashSet<String>,
) -> bool {
    if pre_turn_steps >= steps.len() {
        return false;
    }
    let slice = &steps[pre_turn_steps..];
    let mut sub_ids: Vec<String> = Vec::new();
    let mut bg_ids: Vec<(String, String, Option<String>)> = Vec::new();
    let mut unbound_spawn_calls: usize = 0;
    let mut reported_sub: HashMap<String, usize> = HashMap::new();
    let mut reported_bg: HashMap<String, usize> = HashMap::new();
    let mut canceled_bg: HashSet<String> = stopped_bg.clone();
    let mut not_running_bg: HashSet<String> = HashSet::new();
    let mut open_calls: VecDeque<(String, Value)> = VecDeque::new();
    for (idx, s) in slice.iter().enumerate() {
        match s["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                open_calls.clear();
                for tc in s["tool_calls"].as_array().into_iter().flatten() {
                    let name = tc["name"].as_str().unwrap_or("");
                    if is_agy_spawn_tool(name, &tc["args"]) {
                        unbound_spawn_calls += 1;
                    } else if name.eq_ignore_ascii_case("send_message") {
                        if let Some(recip) = agy_recipient(&tc["args"]) {
                            if !sub_ids.iter().any(|id| id == recip) {
                                sub_ids.push(recip.to_string());
                            }
                            reported_sub.remove(recip);
                        }
                    }
                    open_calls.push_back((name.to_string(), tc["args"].clone()));
                }
            }
            "GENERIC" => {
                let content = s["content"].as_str().unwrap_or("");
                let call = open_calls.pop_front();
                let is_spawn_call = call.as_ref().is_some_and(|(n, a)| is_agy_spawn_tool(n, a));
                let created = if call.as_ref().is_none_or(|(n, a)| is_agy_spawn_tool(n, a)) {
                    extract_created_subagent_ids(content)
                } else {
                    Vec::new()
                };
                if !created.is_empty() {
                    if is_spawn_call {
                        unbound_spawn_calls = unbound_spawn_calls.saturating_sub(1);
                    }
                    for sub_id in created {
                        if !sub_ids.iter().any(|id| id == &sub_id) {
                            sub_ids.push(sub_id);
                        }
                    }
                } else if matches!(s["status"].as_str(), Some("ERROR" | "INVALID")) && is_spawn_call {
                    unbound_spawn_calls = unbound_spawn_calls.saturating_sub(1);
                }
                if s["status"].as_str() == Some("RUNNING")
                    && call.as_ref().is_none_or(|(n, _)| is_agy_bg_tool(n))
                {
                    if let Some(parsed) = parse_agy_bg_task(content) {
                        let (kind, is_daemon, timer_cond, _) = match call {
                            Some((name, args)) => agy_bg_meta(&name, &args, &parsed.description),
                            None => agy_bg_meta("", &Value::Null, &parsed.description),
                        };
                        if !is_daemon && !bg_ids.iter().any(|(id, _, _)| id == &parsed.id) {
                            bg_ids.push((parsed.id, kind, timer_cond));
                        }
                    }
                } else if let Some(notice) = parse_agy_manage_task_terminal(
                    s,
                    call.as_ref().map(|(n, a)| (n.as_str(), a)),
                ) {
                    match notice {
                        AgyTaskNotice::Canceled { id, .. } => {
                            canceled_bg.insert(id);
                        }
                        AgyTaskNotice::Finished { id, .. } => {
                            not_running_bg.insert(id);
                        }
                        AgyTaskNotice::Message { .. } => {}
                    }
                }
            }
            "SYSTEM_MESSAGE" => {
                if s["status"].as_str().is_none_or(|st| st == "DONE") {
                    let content = s["content"].as_str().unwrap_or("");
                    for sub_id in &sub_ids {
                        if content.contains(&format!("sender={sub_id} ")) || content.contains(&format!("sender={sub_id}\n")) {
                            reported_sub.insert(sub_id.clone(), idx);
                        }
                    }
                    if let Some(notice) = agy_task_notice(content) {
                        let sender = match &notice {
                            AgyTaskNotice::Finished { id, .. } | AgyTaskNotice::Canceled { id, .. } => id.as_str(),
                            AgyTaskNotice::Message { sender, .. } => sender.as_str(),
                        };
                        match &notice {
                            AgyTaskNotice::Finished { id, .. } | AgyTaskNotice::Canceled { id, .. } => {
                                reported_bg.insert(id.clone(), idx);
                            }
                            AgyTaskNotice::Message { sender: s_id, .. } => {
                                // Only one-shot `schedule` timers settle via plain message notices;
                                // `run_command` / `run_workflow` can emit non-terminal progress notices
                                // (e.g. `NotificationTimeoutSeconds`: "Background command is still running after Ns")
                                // and only finish via `Finished` / `Canceled`.
                                if bg_ids.iter().any(|(id, kind, _)| id == s_id && kind == "timer") {
                                    reported_bg.insert(s_id.clone(), idx);
                                }
                            }
                        }
                        if sender != "system" {
                            for (bg_id, _, timer_cond) in &bg_ids {
                                if bg_id != sender
                                    && (timer_cond.as_deref() == Some("any")
                                        || timer_cond.as_deref() == Some(sender))
                                {
                                    canceled_bg.insert(bg_id.clone());
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if sub_ids.is_empty() && bg_ids.is_empty() && unbound_spawn_calls == 0 {
        return false;
    }
    if unbound_spawn_calls > 0 {
        return match slice.iter().rposition(is_agy_wakeup) {
            None => true,
            Some(wi) => !slice[wi + 1..].iter().any(is_agy_final_reply),
        };
    }
    for sub_id in &sub_ids {
        if stopped_subs.contains(sub_id) {
            continue;
        }
        let Some(&report_idx) = reported_sub.get(sub_id) else {
            return true;
        };
        if !slice[report_idx + 1..].iter().any(is_agy_final_reply) {
            return true;
        }
    }
    for (bg_id, _, _) in &bg_ids {
        if canceled_bg.contains(bg_id) {
            continue;
        }
        if let Some(&report_idx) = reported_bg.get(bg_id) {
            if !slice[report_idx + 1..].iter().any(is_agy_final_reply) {
                return true;
            }
            continue;
        }
        if not_running_bg.contains(bg_id) {
            continue;
        }
        return true;
    }
    false
}

#[allow(dead_code)]
pub(super) fn has_pending_agy_async_turn(brain_dir: &std::path::Path, parent_sid: &str, pre_turn_steps: usize) -> bool {
    let steps = read_agy_transcript_steps(brain_dir, parent_sid);
    has_pending_agy_async_steps(&steps, pre_turn_steps)
}

#[derive(Debug, Clone)]
pub(super) struct AgyBgTask {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) description: String,
    pub(super) started_at: i64,
    pub(super) output_file: Option<String>,
    pub(super) tc_id: Option<String>,
    pub(super) is_daemon: bool,
    pub(super) timer_cond: Option<String>,
    pub(super) done: bool,
    pub(super) stopped: bool,
    pub(super) announced: bool,
    pub(super) result: Option<(String, bool)>,
    pub(super) reported_at_step: Option<usize>,
}

impl AgyBgTask {
    pub(super) fn to_proto(&self) -> BackgroundTask {
        BackgroundTask {
            id: self.id.clone(),
            kind: self.kind.clone(),
            description: if self.description.is_empty() { self.id.clone() } else { self.description.clone() },
            started_at: self.started_at,
            output_file: self.output_file.clone(),
            unstoppable: true,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct AgyLaneCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) args: Value,
}

pub(super) fn settle_bg_tasks_with_notice(
    tasks: &mut [AgyBgTask],
    step_idx: Option<usize>,
    notice: &AgyTaskNotice,
    from_manage_task: bool,
    out: &mut AgyOut,
    announce: bool,
) -> bool {
    let sender = match notice {
        AgyTaskNotice::Finished { id, .. } | AgyTaskNotice::Canceled { id, .. } => id.as_str(),
        AgyTaskNotice::Message { sender, .. } => sender.as_str(),
    };
    let mut settled = false;
    for t in tasks.iter_mut() {
        if t.done {
            continue;
        }
        match notice {
            AgyTaskNotice::Finished { id, output, is_error } if t.id == *id => {
                t.done = true;
                if from_manage_task {
                    t.stopped = true;
                }
                t.reported_at_step = step_idx;
                let truncated = crate::util::truncate(output, 64 * 1024);
                t.result = Some((truncated.clone(), *is_error));
                if let Some(tc_id) = t.tc_id.take() {
                    out.push(EventBody::ToolResult { id: tc_id, output: truncated, is_error: *is_error });
                }
                if announce && !t.announced {
                    t.announced = true;
                    let status = if *is_error { "failed" } else { "completed" };
                    let what = if t.description.is_empty() { &t.id } else { &t.description };
                    out.push(crate::adapters::bg_task_event(status, what, false));
                }
                settled = true;
            }
            AgyTaskNotice::Canceled { id, output } if t.id == *id => {
                t.done = true;
                if from_manage_task {
                    t.stopped = true;
                }
                t.reported_at_step = step_idx;
                let truncated = crate::util::truncate(output, 64 * 1024);
                t.result = Some((truncated.clone(), true));
                if let Some(tc_id) = t.tc_id.take() {
                    out.push(EventBody::ToolResult { id: tc_id, output: truncated, is_error: true });
                }
                if announce && !t.announced {
                    t.announced = true;
                    let what = if t.description.is_empty() { &t.id } else { &t.description };
                    out.push(crate::adapters::bg_task_event("stopped", what, false));
                }
                settled = true;
            }
            AgyTaskNotice::Message { sender: s, output } if !from_manage_task && t.id == *s && t.kind == "timer" => {
                t.done = true;
                t.reported_at_step = step_idx;
                let truncated = crate::util::truncate(output, 64 * 1024);
                t.result = Some((truncated.clone(), false));
                if let Some(tc_id) = t.tc_id.take() {
                    out.push(EventBody::ToolResult { id: tc_id, output: truncated, is_error: false });
                }
                if announce && !t.announced {
                    t.announced = true;
                    let what = if t.description.is_empty() { &t.id } else { &t.description };
                    out.push(crate::adapters::bg_task_event("completed", what, false));
                }
                settled = true;
            }
            _ => {
                if !from_manage_task
                    && sender != "system"
                    && t.id != sender
                    && (t.timer_cond.as_deref() == Some("any") || t.timer_cond.as_deref() == Some(sender))
                {
                    t.done = true;
                    t.announced = true;
                    t.reported_at_step = step_idx;
                    t.result = Some((String::new(), false));
                    if let Some(tc_id) = t.tc_id.take() {
                        out.push(EventBody::ToolResult { id: tc_id, output: String::new(), is_error: false });
                    }
                    settled = true;
                }
            }
        }
    }
    settled
}

pub(super) fn settle_bg_tasks_with_system(
    tasks: &mut [AgyBgTask],
    step_idx: usize,
    step: &Value,
    out: &mut AgyOut,
    announce: bool,
) -> bool {
    if !is_agy_system(step) || step["status"].as_str() != Some("DONE") {
        return false;
    }
    let content = step["content"].as_str().unwrap_or("");
    let Some(notice) = agy_task_notice(content) else {
        return false;
    };
    settle_bg_tasks_with_notice(tasks, Some(step_idx), &notice, false, out, announce)
}

pub(super) fn settle_agy_bg_with_acp_notice(
    agy: &mut AgyState,
    st: &mut State,
    em: &Emitter,
    notice: &AgyTaskNotice,
) -> bool {
    let mut out = vec![];
    let mut settled = settle_bg_tasks_with_notice(&mut agy.bg_tasks, None, notice, true, &mut out, true);
    settled |= settle_bg_tasks_with_notice(&mut agy.carry.bg_tasks, None, notice, true, &mut out, true);
    if !out.is_empty() || settled {
        for body in out {
            if let EventBody::ToolResult { id: tid, .. } = &body {
                if let Some(tool) = st.tools.get_mut(tid) {
                    tool.done = true;
                }
                agy.open_bg_calls.retain(|(x, _)| x != tid);
            }
            em.event(body);
        }
        agy.carry.bg_tasks.retain(|b| !b.done);
        em.background_tasks(current_agy_tasks(agy));
    }
    settled
}

pub(super) fn settle_bg_tasks_with_manage_task_steps(
    primary: &mut [AgyBgTask],
    carried: &mut [AgyBgTask],
    seen_steps: &mut HashSet<usize>,
    steps: &[Value],
    from_step: usize,
    out: &mut AgyOut,
    announce: bool,
) -> bool {
    let mut settled = false;
    let mut open_calls: VecDeque<(String, Value)> = VecDeque::new();
    for (idx, step) in steps.iter().enumerate().skip(from_step) {
        if !agy_step_settled(step) {
            if step["type"].as_str() == Some("GENERIC") {
                let _ = open_calls.pop_front();
                continue;
            }
            break;
        }
        match step["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                open_calls.clear();
                for tc in step["tool_calls"].as_array().into_iter().flatten() {
                    open_calls.push_back((tc["name"].as_str().unwrap_or("").to_string(), tc["args"].clone()));
                }
            }
            "GENERIC" => {
                let call = open_calls.pop_front();
                let call_ref = call.as_ref().map(|(n, a)| (n.as_str(), a));
                if let Some(notice) = parse_agy_manage_task_terminal(step, call_ref) {
                    if seen_steps.insert(idx) {
                        settled |= settle_bg_tasks_with_notice(primary, Some(idx), &notice, true, out, announce);
                        settled |= settle_bg_tasks_with_notice(carried, Some(idx), &notice, true, out, announce);
                    }
                }
            }
            _ => {}
        }
    }
    settled
}

/// Tool calls read from a transcript, waiting for the GENERIC steps that carry their results
#[derive(Debug, Default)]
pub(super) struct AgyToolLane {
    /// Open tool calls in call order; GENERIC results come back in the same order
    pub(super) open: Vec<AgyLaneCall>,
    /// Upcoming GENERIC steps that belong to calls we don't show (`send_message` back to the parent…)
    pub(super) skip: usize,
    /// Background tasks (`run_command`, `run_workflow`, `schedule`): result arrives as a SYSTEM_MESSAGE
    pub(super) background: Vec<AgyBgTask>,
}

impl AgyToolLane {
    pub(super) fn busy(&self) -> bool {
        !self.open.is_empty() || self.background.iter().any(|b| !b.done)
    }

    pub(super) fn push_open(&mut self, id: String, name: String, args: Value) {
        self.open.push(AgyLaneCall { id, name, args });
    }

    /// A settled GENERIC step: the result of the oldest open call (or the start of its background task)
    pub(super) fn generic(&mut self, watch_out: &mut AgyOut, step: &Value) {
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        if self.open.is_empty() {
            return;
        }
        let call = self.open.remove(0);
        let content = step["content"].as_str().unwrap_or("");
        if step["status"].as_str() == Some("RUNNING") && is_agy_bg_tool(&call.name) {
            if let Some(parsed) = parse_agy_bg_task(content) {
                let (kind, is_daemon, timer_cond, desc) = agy_bg_meta(&call.name, &call.args, &parsed.description);
                if !is_daemon {
                    self.background.push(AgyBgTask {
                        id: parsed.id,
                        kind,
                        description: desc,
                        started_at: now_ms(),
                        output_file: parsed.output_file,
                        tc_id: Some(call.id),
                        is_daemon: false,
                        timer_cond,
                        done: false,
                        stopped: false,
                        announced: false,
                        result: None,
                        reported_at_step: None,
                    });
                    return;
                }
            }
        }
        if is_agy_manage_task_tool(&call.name) {
            if let Some(notice) = parse_agy_manage_task_terminal(step, Some((&call.name, &call.args))) {
                settle_bg_tasks_with_notice(&mut self.background, None, &notice, true, watch_out, false);
                self.background.retain(|b| !b.done);
            }
        }
        let out = clean_agy_generic_output(content, step["media"].as_array());
        watch_out.push(EventBody::ToolResult {
            id: call.id,
            output: crate::util::truncate(&out, 64 * 1024),
            is_error: matches!(step["status"].as_str(), Some("ERROR" | "INVALID")),
        });
    }

    /// A SYSTEM_MESSAGE: fills a background task's result when it reports finished/canceled
    pub(super) fn system(&mut self, watch_out: &mut AgyOut, step: &Value) {
        settle_bg_tasks_with_system(&mut self.background, 0, step, watch_out, false);
        self.background.retain(|b| !b.done);
    }

    pub(super) fn close_all(&mut self, watch_out: &mut AgyOut) {
        for tc_id in self
            .open
            .drain(..)
            .map(|c| c.id)
            .chain(self.background.drain(..).filter(|b| !b.done).filter_map(|b| b.tc_id))
        {
            watch_out.push(EventBody::ToolResult { id: tc_id, output: String::new(), is_error: false });
        }
    }
}

/// Events produced by one pass of the watch; `AgyWatch::flush_out` sends them, reopening a detached turn first
type AgyOut = Vec<EventBody>;

#[derive(Debug, Default)]
pub(super) struct AgySubagentTracker {
    pub(super) start_step: usize,
    pub(super) next_step: usize,
    pub(super) lane: AgyToolLane,
    /// Message sent back to the parent via `send_message`
    pub(super) reply: Option<String>,
    /// Last plain-text PLANNER_RESPONSE fallback if no `send_message` was used
    pub(super) last_text: Option<String>,
    pub(super) done: bool,
    pub(super) transcript: AgyTranscript,
    /// Background task description (from the call that started it)
    pub(super) desc: String,
    /// When the watch first saw it (ms), for the background task list
    pub(super) started_at: i64,
    /// Stopped from the background task list
    pub(super) stopped: bool,
    /// Its "finished" line was posted
    pub(super) announced: bool,
    /// Its "waiting for an approval" error was posted
    pub(super) stall_reported: bool,
    /// Parent transcript step index of the latest `SYSTEM_MESSAGE` from this subagent
    pub(super) reported_at_step: Option<usize>,
    /// Latest tool name executed by this subagent (for BgTasks inline summary)
    pub(super) activity: Option<String>,
    /// Short detail for the active tool
    pub(super) activity_detail: Option<String>,
    /// Cumulative tool calls executed by this subagent
    pub(super) tool_uses: u64,
    /// Cumulative tokens across PLANNER_RESPONSE / CHECKPOINT steps
    pub(super) total_tokens: u64,
}

impl AgySubagentTracker {
    pub(super) fn to_proto(
        &self,
        id: &str,
        tool_use_id: Option<String>,
        fallback_desc: &str,
    ) -> BackgroundTask {
        let desc = if !self.desc.is_empty() {
            self.desc.clone()
        } else if !fallback_desc.is_empty() {
            fallback_desc.to_string()
        } else {
            id.chars().take(8).collect()
        };
        BackgroundTask {
            id: id.to_string(),
            kind: "local_agent".into(),
            description: desc,
            started_at: self.started_at,
            output_file: None,
            unstoppable: false,
            tool_use_id,
            activity: self.activity.clone(),
            activity_detail: self.activity_detail.clone(),
            tool_uses: (self.tool_uses > 0).then_some(self.tool_uses),
            total_tokens: (self.total_tokens > 0).then_some(self.total_tokens),
            inspectable: true,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct AgyPendingCall {
    pub(super) seq: u64,
    pub(super) name: String,
    pub(super) target_subagent: Option<String>,
    /// Shown in the background task list for the subagent it starts
    pub(super) desc: String,
    /// Original tool call input so `_yiTaskId` can be merged when settled for historical 3A replay
    pub(super) input: Value,
}

/// Background task description for a subagent call: its role, else the start of its prompt / message
pub(super) fn agy_task_desc(input: &Value) -> String {
    let first = input["Subagents"].as_array().and_then(|a| a.first()).unwrap_or(input);
    let pick = |v: &Value| {
        ["Role", "TypeName", "name", "Prompt", "Message", "brief", "prompt", "message"]
            .iter()
            .find_map(|k| v[*k].as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(|s| crate::util::truncate(&s.replace(char::is_whitespace, " "), 80))
    };
    pick(first).or_else(|| pick(input)).unwrap_or_default()
}

/// Running subagents and background tasks handed from one watch to the next across a prompt
#[derive(Debug, Default)]
pub(super) struct AgyCarry {
    pub(super) subs: Vec<(String, AgySubagentTracker)>,
    pub(super) calls: HashMap<String, AgyPendingCall>,
    pub(super) bg_tasks: Vec<AgyBgTask>,
    pub(super) unresumed_items: VecDeque<AgyWakeReplayItem>,
}

impl AgyCarry {
    pub(super) fn is_empty(&self) -> bool {
        self.subs.is_empty() && self.bg_tasks.is_empty()
    }
}

/// What a pass of the watch decided
#[derive(Debug)]
pub(super) enum AgyStep {
    /// Keep waiting
    Wait,
    /// An intermediate wakeup turn finished while other subagents or background tasks keep running
    CycleEnd,
    /// Finished; the request (if any) goes to agy
    Done(Option<Value>),
}

/// Antigravity subagents (`invoke_subagent`, `send_message` to one, `swarm`) and background tasks (`run_command`,
/// `run_workflow`, `schedule`) run asynchronously: agy ends the prompt turn after launching them, and when they report
/// back it wakes the parent by itself, outside any ACP prompt. Some versions stream ACP updates during a wakeup,
/// but there is no prompt response to finalize them. This follows the transcripts on disk. Running subagents and
/// background tasks are listed in `background_tasks`, and the parent's wakeup reopens the session (Running, then TurnEnd)
#[derive(Debug)]
pub(super) struct AgyWatch {
    pub(super) parent_sid: String,
    pub(super) brain_dir: std::path::PathBuf,
    pub(super) pre_turn_steps: usize,
    /// Steps in the parent's transcript when the prompt returned: everything before was streamed, so only a
    /// SYSTEM_MESSAGE after them can be the wakeup
    pub(super) wake_from: usize,
    pub(super) pending_flush: Option<AgyPendingPromptFlush>,
    pub(super) next_parent_discover_step: usize,
    pub(super) discover_open: VecDeque<(String, Value)>,
    pub(super) stop_reason: Option<String>,
    pub(super) pending_calls: HashMap<String, AgyPendingCall>,
    pub(super) open_bg_calls: VecDeque<(String, String)>,
    pub(super) subagents: HashMap<String, AgySubagentTracker>,
    pub(super) subagent_order: Vec<String>,
    pub(super) bg_tasks: Vec<AgyBgTask>,
    pub(super) seen_system_steps: HashSet<usize>,
    /// First step index of the current wakeup cycle to stream/emit
    pub(super) cycle_start: Option<usize>,
    pub(super) wakeup_msg_idx: Option<usize>,
    /// When `wakeup_msg_idx` last advanced to a newer SYSTEM_MESSAGE
    pub(super) wakeup_seen_at: Option<tokio::time::Instant>,
    pub(super) next_parent_emit_step: usize,
    /// Highest parent step index + 1 where a step was actually emitted
    pub(super) emitted_until: usize,
    pub(super) parent_lane: AgyToolLane,
    pub(super) parent: AgyTranscript,
    pub(super) wakeup_stable_ticks: usize,
    pub(super) started_at: tokio::time::Instant,
    pub(super) last_acp_activity: Option<tokio::time::Instant>,
    /// Text already previewed from the current in-progress planner step
    pub(super) preview: Option<(usize, String)>,
    pub(super) all_subagents_done_at: Option<tokio::time::Instant>,
    /// True when the watch exits via grace/idle timeout rather than a completed planner reply
    pub(super) grace_expired: bool,
    /// Allow-all launches agy with --dangerously-skip-permissions, so subagents never wait for approval there
    pub(super) stall_check: bool,
    /// The turn already ended (TurnEnd sent); the parent's wakeup reopens it with a Running status first
    pub(super) detached: bool,
    pub(super) reopened: bool,
    /// This pass produced the parent's own events (its wakeup), which reopen a detached turn
    pub(super) wake: bool,
    pub(super) wake_failed: bool,
    pub(super) compacted: bool,
    pub(super) next_call_seq: u64,
    pub(super) prompt_flushed_until: usize,
    pub(super) unresumed_items: VecDeque<AgyWakeReplayItem>,
    pub(super) out: AgyOut,
    pub(super) settled_tc_ids: Vec<String>,
}

impl AgyWatch {
    pub(super) fn new(
        parent_sid: String,
        brain_dir: std::path::PathBuf,
        pre_turn_steps: usize,
        wake_from: usize,
        stop_reason: Option<String>,
        pending_calls: HashMap<String, AgyPendingCall>,
        send_baselines: HashMap<String, usize>,
        stall_check: bool,
    ) -> Self {
        let next_call_seq = pending_calls.values().map(|c| c.seq).max().unwrap_or(0);
        let mut watch = Self {
            parent_sid,
            brain_dir,
            pre_turn_steps,
            wake_from: wake_from.max(pre_turn_steps),
            pending_flush: None,
            next_parent_discover_step: pre_turn_steps,
            discover_open: VecDeque::new(),
            stop_reason,
            pending_calls,
            open_bg_calls: VecDeque::new(),
            subagents: HashMap::new(),
            subagent_order: vec![],
            bg_tasks: vec![],
            seen_system_steps: HashSet::new(),
            cycle_start: None,
            wakeup_msg_idx: None,
            wakeup_seen_at: None,
            next_parent_emit_step: pre_turn_steps,
            emitted_until: 0,
            parent_lane: AgyToolLane::default(),
            parent: AgyTranscript::default(),
            wakeup_stable_ticks: 0,
            started_at: tokio::time::Instant::now(),
            last_acp_activity: None,
            preview: None,
            all_subagents_done_at: None,
            grace_expired: false,
            stall_check,
            detached: false,
            reopened: false,
            wake: false,
            wake_failed: false,
            compacted: false,
            next_call_seq,
            prompt_flushed_until: 0,
            unresumed_items: VecDeque::new(),
            out: vec![],
            settled_tc_ids: vec![],
        };
        for (sid, baseline) in send_baselines {
            watch.add_subagent(sid, Some(baseline));
        }
        watch
    }

    pub(super) fn with_open_bg_calls(mut self, calls: VecDeque<(String, String)>) -> Self {
        self.open_bg_calls = calls;
        self
    }

    pub(super) fn with_pending_flush(mut self, pending_flush: Option<AgyPendingPromptFlush>) -> Self {
        self.pending_flush = pending_flush;
        self
    }

    pub(super) fn with_parent_transcript(mut self, parent: AgyTranscript) -> Self {
        self.parent = parent;
        self
    }

    pub(super) fn adopt_prompt_subs(
        &mut self,
        order: Vec<String>,
        mut subs: HashMap<String, AgySubagentTracker>,
        discover_step: usize,
        discover_open: VecDeque<(String, Value)>,
    ) {
        self.next_parent_discover_step = self.next_parent_discover_step.max(discover_step);
        self.discover_open = discover_open;
        for id in order {
            if let Some(t) = subs.remove(&id) {
                if !self.subagents.contains_key(&id) {
                    if !t.done {
                        self.all_subagents_done_at = None;
                    }
                    self.subagent_order.push(id.clone());
                    self.subagents.insert(id, t);
                }
            }
        }
    }

    pub(super) fn add_subagent(&mut self, sub_id: String, explicit_start: Option<usize>) {
        if add_subagent_to_map(
            &mut self.subagent_order,
            &mut self.subagents,
            &self.brain_dir,
            &self.parent_sid,
            sub_id,
            explicit_start,
        ) {
            self.all_subagents_done_at = None;
        }
    }

    pub(super) fn add_bg_task(&mut self, task: AgyBgTask) {
        if self.bg_tasks.iter().any(|b| b.id == task.id) {
            return;
        }
        if !task.done && !task.is_daemon {
            self.all_subagents_done_at = None;
        }
        self.bg_tasks.push(task);
    }

    /// Take over subagents and background tasks still running from the previous watch
    pub(super) fn adopt(&mut self, carry: AgyCarry) {
        for (id, t) in carry.subs {
            if !self.subagents.contains_key(&id) {
                self.subagent_order.push(id.clone());
                self.subagents.insert(id, t);
                self.all_subagents_done_at = None;
            }
        }
        self.pending_calls.extend(carry.calls);
        for b in carry.bg_tasks {
            self.add_bg_task(b);
        }
        self.unresumed_items.extend(carry.unresumed_items);
    }

    pub(super) fn adopt_bg(&mut self, bg_tasks: Vec<AgyBgTask>, seen_system_steps: HashSet<usize>) {
        self.seen_system_steps.extend(seen_system_steps);
        for b in bg_tasks {
            self.add_bg_task(b);
        }
    }

    /// Running subagents and background tasks
    pub(super) fn tasks(&mut self) -> Vec<BackgroundTask> {
        let mut v = vec![];
        let mut seen = HashSet::new();
        for id in &self.subagent_order {
            let Some(t) = self.subagents.get_mut(id) else { continue };
            let matched_call = self
                .pending_calls
                .iter()
                .find(|(_, c)| c.target_subagent.as_deref() == Some(id.as_str()));
            if t.desc.is_empty() {
                if let Some((_, c)) = matched_call {
                    t.desc = c.desc.clone();
                }
            }
            if !t.done && seen.insert(id.clone()) {
                v.push(t.to_proto(id, matched_call.map(|(k, _)| k.clone()), ""));
            }
            for b in &t.lane.background {
                if !b.done && !b.is_daemon && seen.insert(b.id.clone()) {
                    v.push(b.to_proto());
                }
            }
        }
        for b in &self.bg_tasks {
            if !b.done && !b.is_daemon && seen.insert(b.id.clone()) {
                v.push(b.to_proto());
            }
        }
        v
    }

    /// Mark a subagent stopped from the background task list; the caller sends session/cancel for it
    pub(super) fn stop(&mut self, id: &str) -> bool {
        let _ = self.tasks();
        let Some(t) = self.subagents.get_mut(id).filter(|t| !t.done) else {
            return false;
        };
        t.done = true;
        t.stopped = true;
        t.announced = true;
        let name = if t.desc.is_empty() { id.chars().take(8).collect() } else { t.desc.clone() };
        let mut sub_out = vec![];
        t.lane.close_all(&mut sub_out);
        // Its call won't get a report; close it now (a restart waiting for the task list to empty comes next)
        let calls: Vec<String> =
            self.pending_calls.iter().filter(|(_, c)| c.target_subagent.as_deref() == Some(id)).map(|(k, _)| k.clone()).collect();
        for k in calls {
            if let Some(call) = self.pending_calls.remove(&k) {
                emit_agy_bound_call(&k, &call, id, &mut self.out);
            }
            self.out.push(EventBody::ToolResult { id: k, output: String::new(), is_error: true });
        }
        self.out.push(crate::adapters::bg_task_event_with_id("stopped", &name, true, Some(id)));
        true
    }

    pub(super) fn running_subagents(&self) -> Vec<String> {
        self.subagent_order.iter().filter(|id| self.subagents.get(*id).is_some_and(|t| !t.done)).cloned().collect()
    }

    pub(super) fn reply_id(&self, step: &Value, index: usize) -> String {
        let step_id = step["step_index"].as_u64().unwrap_or(index as u64);
        format!("agy-wake-{}-a-{step_id}", self.parent_sid)
    }

    pub(super) fn thinking_id(&self, step: &Value, index: usize) -> String {
        let step_id = step["step_index"].as_u64().unwrap_or(index as u64);
        format!("agy-wake-{}-t-{step_id}", self.parent_sid)
    }

    pub(super) fn preview_reply(&mut self, step: &Value, index: usize) {
        if step["type"] != "PLANNER_RESPONSE" {
            return;
        }
        let Some(text) = step["content"].as_str().filter(|text| !text.trim().is_empty()) else { return };
        let previous = self.preview.as_ref().filter(|(i, _)| *i == index).map_or("", |(_, text)| text.as_str());
        if let Some(delta) = text.strip_prefix(previous).filter(|delta| !delta.is_empty()) {
            self.out.push(EventBody::assistant_delta(self.reply_id(step, index), delta));
            self.preview = Some((index, text.to_string()));
        }
    }

    /// Send what this pass produced. A detached turn is reopened (status Running) before the parent's wakeup;
    /// the subagents' own events go out while the session is idle, like a background task's
    pub(super) fn flush_out(&mut self, em: &Emitter) {
        for (sub_id, t) in &self.subagents {
            sync_agy_subagent_meta(em, sub_id, t);
        }
        if self.detached && !self.reopened && self.wake {
            self.reopened = true;
            em.status(SessionStatus::Running, None);
        }
        for body in self.out.drain(..) {
            if let EventBody::ToolResult { id, .. } = &body {
                self.settled_tc_ids.push(id.clone());
            }
            em.event(body);
        }
    }
}

pub(super) fn subagent_summary_text(t: &AgySubagentTracker) -> String {
    if t.stopped {
        return String::new();
    }
    t.reply.clone().or_else(|| t.last_text.clone()).unwrap_or_default()
}

pub(super) fn extract_system_message_content(msg: &str) -> Option<String> {
    let (_, rest) = msg.split_once("content=")?;
    let trimmed = rest.split("</SYSTEM_MESSAGE>").next().unwrap_or(rest).trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

const AGY_SUBAGENT_STALL: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) fn agy_step_handled_before(steps: &[Value], report_step: Option<usize>, wake_from: usize) -> bool {
    let Some(si) = report_step else {
        return false;
    };
    si < wake_from
        && steps
            .get(si + 1..wake_from.min(steps.len()))
            .is_some_and(|tail| tail.iter().any(is_agy_final_reply))
}

fn add_subagent_to_map(
    order: &mut Vec<String>,
    map: &mut HashMap<String, AgySubagentTracker>,
    brain_dir: &std::path::Path,
    parent_sid: &str,
    sub_id: String,
    explicit_start: Option<usize>,
) -> bool {
    if map.contains_key(&sub_id) {
        return false;
    }
    let start_step = explicit_start.unwrap_or_else(|| {
        // Reused via send_message: start at the last message from this parent, else from the beginning
        let steps = read_agy_transcript_steps(brain_dir, &sub_id);
        steps
            .iter()
            .rposition(|s| is_agy_system(s) && s["content"].as_str().unwrap_or("").contains(parent_sid))
            .unwrap_or(0)
    });
    order.push(sub_id.clone());
    map.insert(
        sub_id,
        AgySubagentTracker {
            start_step,
            next_step: start_step,
            started_at: crate::util::now_ms(),
            ..Default::default()
        },
    );
    true
}

fn reopen_subagent_for_send(tracker: &mut AgySubagentTracker, step_idx: usize, explicit_baseline: Option<usize>) -> bool {
    if tracker.done && (tracker.reported_at_step.is_some_and(|r| step_idx > r) || explicit_baseline.is_some()) {
        tracker.done = false;
        tracker.stopped = false;
        tracker.announced = false;
        tracker.reply = None;
        tracker.reported_at_step = None;
        tracker.stall_reported = false;
        if let Some(b) = explicit_baseline {
            tracker.next_step = tracker.next_step.max(b);
        }
        true
    } else {
        false
    }
}

pub(super) fn bind_agy_pending_subagent_call(
    pending_calls: &mut HashMap<String, AgyPendingCall>,
    sub_id: &str,
    call_name: Option<&str>,
    call_args: Option<&Value>,
) {
    let want_desc = call_args.map(agy_task_desc).unwrap_or_default();
    let is_matching_kind = |c: &AgyPendingCall| {
        if c.target_subagent.is_some() {
            return false;
        }
        match call_name {
            Some(cn) if cn.eq_ignore_ascii_case("invoke_subagent") || cn.eq_ignore_ascii_case("swarm") => {
                c.name.eq_ignore_ascii_case(cn)
            }
            _ => c.name.eq_ignore_ascii_case("invoke_subagent") || c.name.eq_ignore_ascii_case("swarm"),
        }
    };
    let exact = if !want_desc.is_empty() {
        pending_calls
            .iter()
            .filter(|(_, c)| is_matching_kind(c) && c.desc == want_desc)
            .min_by(|(ka, a), (kb, b)| a.seq.cmp(&b.seq).then_with(|| ka.cmp(kb)))
            .map(|(k, _)| k.clone())
    } else {
        None
    };
    let picked = exact.or_else(|| {
        pending_calls
            .iter()
            .filter(|(_, c)| is_matching_kind(c))
            .min_by(|(ka, a), (kb, b)| a.seq.cmp(&b.seq).then_with(|| ka.cmp(kb)))
            .map(|(k, _)| k.clone())
    });
    if let Some(call_id) = picked {
        if let Some(call) = pending_calls.get_mut(&call_id) {
            call.target_subagent = Some(sub_id.to_string());
        }
    }
}

fn sync_agy_subagent_meta(em: &Emitter, id: &str, t: &AgySubagentTracker) {
    let status = if t.stopped {
        "stopped"
    } else if t.done {
        "completed"
    } else {
        "running"
    };
    let desc = t.desc.clone();
    let started_at = t.started_at;
    let tool_uses = t.tool_uses;
    let total_tokens = t.total_tokens;
    let done = t.done;
    let now = crate::util::now_ms();
    em.subagent_meta(id, |rec| {
        rec.status = status.into();
        if !desc.is_empty() {
            rec.description = desc;
        }
        if rec.started_at.is_none() && started_at > 0 {
            rec.started_at = Some(started_at);
        }
        if done {
            if rec.ended_at.is_none() {
                rec.ended_at = Some(now);
            }
        } else {
            rec.ended_at = None;
        }
        if tool_uses > 0 {
            rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(tool_uses));
        }
        if total_tokens > 0 {
            rec.total_tokens = Some(rec.total_tokens.unwrap_or(0).max(total_tokens));
        }
    });
}

fn poll_agy_subagent_tracker(
    tracker: &mut AgySubagentTracker,
    sub_id: &str,
    parent_sid: &str,
    brain_dir: &std::path::Path,
    preloaded: bool,
    stall_check: bool,
    out: &mut AgyOut,
) -> bool {
    if tracker.stopped {
        return false;
    }
    let prev_step = tracker.next_step;
    let prev_done = tracker.done;
    let sub_steps = if preloaded {
        tracker.transcript.changed_at.get_or_insert(tokio::time::Instant::now());
        tracker.transcript.steps.clone()
    } else {
        tracker.transcript.refresh(brain_dir, sub_id)
    };
    while tracker.next_step < sub_steps.len() {
        let step = &sub_steps[tracker.next_step];
        if !agy_step_settled(step) {
            break;
        }
        let step_idx = tracker.next_step;
        match step["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                if let Some(usage) = agy_step_usage(step) {
                    tracker.total_tokens = tracker
                        .total_tokens
                        .saturating_add(usage.input_tokens)
                        .saturating_add(usage.cache_read_tokens)
                        .saturating_add(usage.output_tokens);
                    out.push(EventBody::Usage { usage });
                }
                if let Some(tcs) = step["tool_calls"].as_array().filter(|a| !a.is_empty()) {
                    for (tc_idx, tc) in tcs.iter().enumerate() {
                        let tc_name = tc["name"].as_str().unwrap_or("tool");
                        let tc_args = tc["args"].clone();
                        if tc_name == "send_message" && agy_recipient(&tc_args) == Some(parent_sid) {
                            if let Some(msg) = tc_args["Message"].as_str().or_else(|| tc_args["message"].as_str()) {
                                tracker.reply = Some(msg.to_string());
                            }
                            tracker.lane.skip += 1;
                        } else {
                            // Keep subagent tool calls out of the main timeline; they live in `session.taskEvents`.
                            let tc_id = tc["id"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("agy-sub:{sub_id}:{step_idx}:{tc_idx}"));
                            tracker.tool_uses += 1;
                            tracker.activity = Some(tc_name.to_string());
                            let detail = crate::adapters::summarize_input(tc_name, &tc_args);
                            tracker.activity_detail = (!detail.is_empty()).then(|| crate::util::truncate(&detail, 200));
                            tracker.lane.push_open(tc_id, tc_name.to_string(), tc_args);
                        }
                    }
                } else if let Some(text) = step["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    tracker.last_text = Some(text.to_string());
                }
            }
            "CHECKPOINT" => {
                if let Some(usage) = agy_step_usage(step) {
                    tracker.total_tokens = tracker
                        .total_tokens
                        .saturating_add(usage.input_tokens)
                        .saturating_add(usage.cache_read_tokens)
                        .saturating_add(usage.output_tokens);
                    out.push(EventBody::Usage { usage });
                }
            }
            "GENERIC" => {
                let mut sub_out = vec![];
                tracker.lane.generic(&mut sub_out, step);
                if tracker.lane.skip == 0 && tracker.reply.is_some() && !tracker.lane.busy() {
                    tracker.done = true;
                }
            }
            "SYSTEM_MESSAGE" => {
                let mut sub_out = vec![];
                tracker.lane.system(&mut sub_out, step);
            }
            _ => {}
        }
        tracker.next_step += 1;
    }
    let ended = tracker.next_step > tracker.start_step && sub_steps.get(tracker.next_step - 1).is_some_and(is_agy_final_reply);
    if !tracker.done && !tracker.lane.busy() && ended {
        tracker.done = true;
    }
    // Waiting on a tool call that never got a result, with the transcript at rest: an approval nobody can give.
    // Said once; it stays in the background task list, where it can be stopped
    if stall_check
        && !tracker.done
        && !tracker.stall_reported
        && !tracker.lane.open.is_empty()
        && tracker.next_step == sub_steps.len()
        && tracker.transcript.changed_at.is_some_and(|t| t.elapsed() >= AGY_SUBAGENT_STALL)
    {
        tracker.stall_reported = true;
        out.push(EventBody::error_coded(
            ErrorDetail::new("agy.subagentWaitingApproval"),
            "A subagent is waiting for approval, but agy does not forward subagent approval requests to Yi Console. Stop it in Background Tasks, switch to Bypass All and try again, or handle it in terminal mode.",
        ));
    }
    tracker.next_step != prev_step || tracker.done != prev_done
}

fn flush_ready_calls_with<'a>(
    order: &[String],
    get: impl Fn(&str) -> Option<&'a AgySubagentTracker>,
    pending_calls: &mut HashMap<String, AgyPendingCall>,
    out: &mut AgyOut,
    force_all: bool,
    require_parent_report: bool,
) {
    let is_ready = |t: &AgySubagentTracker| t.done && (!require_parent_report || t.reported_at_step.is_some());
    let trackers: Vec<&AgySubagentTracker> = order.iter().filter_map(|sid| get(sid)).collect();
    let all_done = !trackers.is_empty() && trackers.iter().all(|t| is_ready(t));
    let combined: String = trackers
        .into_iter()
        .map(subagent_summary_text)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut ready: Vec<(String, u64, String)> = vec![];
    for (call_id, call) in pending_calls.iter() {
        if let Some(target) = call.target_subagent.as_deref() {
            if let Some(t) = get(target) {
                if force_all || is_ready(t) {
                    let output = if t.stopped {
                        String::new()
                    } else {
                        let s = subagent_summary_text(t);
                        if !s.is_empty() { s } else { combined.clone() }
                    };
                    ready.push((call_id.clone(), call.seq, output));
                }
            } else if force_all {
                ready.push((call_id.clone(), call.seq, combined.clone()));
            }
        } else if all_done || force_all {
            ready.push((call_id.clone(), call.seq, combined.clone()));
        }
    }
    ready.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    for (call_id, _, output) in ready {
        if let Some(call) = pending_calls.remove(&call_id) {
            if let Some(sub_id) = call.target_subagent.as_deref() {
                emit_agy_bound_call(&call_id, &call, sub_id, out);
            }
        }
        out.push(EventBody::ToolResult {
            id: call_id,
            output: crate::util::truncate(&output, 64 * 1024),
            is_error: false,
        });
    }
}

fn emit_agy_bound_call(call_id: &str, call: &AgyPendingCall, sub_id: &str, out: &mut AgyOut) {
    if call.input.is_null() || sub_id.is_empty() {
        return;
    }
    let mut input = call.input.clone();
    if let Some(obj) = input.as_object_mut() {
        obj.insert("_yiTaskId".into(), json!(sub_id));
    }
    out.push(EventBody::ToolCall {
        id: call_id.to_string(),
        name: call.name.clone(),
        title: if call.desc.is_empty() { call.name.clone() } else { call.desc.clone() },
        input,
        diffs: vec![],
    });
}

pub(super) fn flush_ready_pending_calls(watch: &mut AgyWatch, force_all: bool) {
    flush_ready_calls_with(
        &watch.subagent_order,
        |sid| watch.subagents.get(sid),
        &mut watch.pending_calls,
        &mut watch.out,
        force_all,
        false,
    );
}

pub(super) fn finish_agy_watch(watch: &mut AgyWatch) {
    flush_ready_pending_calls(watch, true);
    for sid in watch.subagent_order.clone() {
        if let Some(t) = watch.subagents.get_mut(&sid) {
            let mut sub_out = vec![];
            t.lane.close_all(&mut sub_out);
        }
    }
    watch.parent_lane.close_all(&mut watch.out);
    for b in &mut watch.bg_tasks {
        if !b.done {
            if let Some(tc_id) = b.tc_id.take() {
                watch.out.push(EventBody::ToolResult { id: tc_id, output: String::new(), is_error: false });
            }
        }
    }
    for (tc_id, _) in watch.open_bg_calls.drain(..) {
        watch.out.push(EventBody::ToolResult { id: tc_id, output: String::new(), is_error: false });
    }
}

/// Stop following the subagents and background tasks (the adapter exits)
pub(super) fn drop_agy_watch(agy: &mut AgyState, em: &Emitter) {
    if let Some(mut watch) = agy.watch.take() {
        finish_agy_watch(&mut watch);
        for body in watch.out {
            em.exit_cleanup_event(body);
        }
        em.watch_active(false);
        em.background_tasks(vec![]);
    }
}

/// End the watch but keep its running subagents and background tasks in `agy.carry`:
/// a new prompt is going out (the parent's own steps would confuse the watch), or the wakeup turn was interrupted
pub(super) fn carry_agy_watch(agy: &mut AgyState, st: &mut State, em: &Emitter) {
    let Some(mut watch) = agy.watch.take() else {
        return;
    };
    let parent_steps = watch.parent.refresh(&watch.brain_dir, &watch.parent_sid);
    for (idx, step) in parent_steps.iter().enumerate().skip(watch.pre_turn_steps) {
        if is_agy_system(step) && step["status"].as_str() == Some("DONE") && watch.seen_system_steps.insert(idx) {
            settle_bg_tasks_with_system(&mut watch.bg_tasks, idx, step, &mut watch.out, true);
        }
    }
    settle_bg_tasks_with_manage_task_steps(
        &mut watch.bg_tasks,
        &mut [],
        &mut watch.seen_system_steps,
        &parent_steps,
        watch.pre_turn_steps,
        &mut watch.out,
        true,
    );
    for id in watch.running_subagents() {
        if let Some(t) = watch.subagents.remove(&id) {
            agy.carry.subs.push((id, t));
        }
    }
    watch.subagent_order.retain(|id| watch.subagents.contains_key(id));
    let carried: Vec<String> = agy.carry.subs.iter().map(|(id, _)| id.clone()).collect();
    let calls: Vec<String> = watch
        .pending_calls
        .iter()
        .filter(|(_, c)| c.target_subagent.as_ref().is_some_and(|t| carried.contains(t)))
        .map(|(k, _)| k.clone())
        .collect();
    for k in calls {
        if let Some(c) = watch.pending_calls.remove(&k) {
            agy.carry.calls.insert(k, c);
        }
    }
    for b in watch.bg_tasks.drain(..) {
        if !b.done && !b.is_daemon {
            agy.carry.bg_tasks.push(b);
        }
    }
    agy.carry.unresumed_items.extend(watch.unresumed_items.drain(..));
    finish_agy_watch(&mut watch);
    watch.flush_out(em);
    mark_watch_settled(agy, st, None, em, &mut watch);
    agy.preserve_parent_from(&mut watch);
    em.watch_active(false);
    em.background_tasks(current_agy_tasks(agy));
}

pub(super) fn mark_watch_settled(
    agy: &mut AgyState,
    st: &mut State,
    spec: Option<&StartSpec>,
    em: &Emitter,
    watch: &mut AgyWatch,
) {
    for id in watch.settled_tc_ids.drain(..) {
        if let Some(t) = st.tools.get_mut(&id) {
            t.done = true;
        }
        agy.open_bg_calls.retain(|(x, _)| x != &id);
    }
    if std::mem::take(&mut watch.compacted) {
        super::rearm_post_compaction_notices(st, spec, em);
    }
}

/// session/cancel for a subagent stopped from the background task list (session/close doesn't stop it)
pub(super) fn stop_agy_subagent(agy: &mut AgyState, st: &mut State, em: &Emitter, id: &str) -> Option<Value> {
    let in_watch = agy.watch.as_mut().is_some_and(|w| w.stop(id));
    let stopped = match agy.watch.as_mut() {
        Some(w) if in_watch => {
            w.flush_out(em);
            em.background_tasks(w.tasks());
            true
        }
        _ => {
            if let Some(t) = agy.prompt_subs.get_mut(id).filter(|t| !t.done) {
                t.done = true;
                t.stopped = true;
                t.announced = true;
                if t.desc.is_empty() {
                    if let Some(c) = agy.pending_calls.values().find(|c| c.target_subagent.as_deref() == Some(id)) {
                        t.desc = c.desc.clone();
                    }
                }
                let name = if t.desc.is_empty() { id.chars().take(8).collect() } else { t.desc.clone() };
                sync_agy_subagent_meta(em, id, t);
                let mut sub_out = vec![];
                t.lane.close_all(&mut sub_out);
                let mut out = vec![];
                let mut calls: Vec<String> = agy
                    .pending_calls
                    .iter()
                    .filter(|(_, c)| c.target_subagent.as_deref() == Some(id))
                    .map(|(k, _)| k.clone())
                    .collect();
                calls.sort();
                for k in calls {
                    if let Some(call) = agy.pending_calls.remove(&k) {
                        emit_agy_bound_call(&k, &call, id, &mut out);
                    }
                    if let Some(tool) = st.tools.get_mut(&k) {
                        tool.done = true;
                    }
                    out.push(EventBody::ToolResult { id: k, output: String::new(), is_error: true });
                }
                for e in out {
                    em.event(e);
                }
                em.event(crate::adapters::bg_task_event_with_id("stopped", &name, true, Some(id)));
                em.background_tasks(current_agy_tasks(agy));
                true
            } else {
                let pos = agy.carry.subs.iter().position(|(sid, t)| sid == id && !t.done)?;
                let (_, mut t) = agy.carry.subs.remove(pos);
                t.done = true;
                t.stopped = true;
                t.announced = true;
                if t.desc.is_empty() {
                    if let Some(c) = agy.carry.calls.values().find(|c| c.target_subagent.as_deref() == Some(id)) {
                        t.desc = c.desc.clone();
                    }
                }
                sync_agy_subagent_meta(em, id, &t);
                let mut sub_out = vec![];
                t.lane.close_all(&mut sub_out);
                let mut out = vec![];
                agy.carry.calls.retain(|k, c| {
                    let mine = c.target_subagent.as_deref() == Some(id);
                    if mine {
                        if let Some(tool) = st.tools.get_mut(k) {
                            tool.done = true;
                        }
                        emit_agy_bound_call(k, c, id, &mut out);
                        out.push(EventBody::ToolResult { id: k.clone(), output: String::new(), is_error: true });
                    }
                    !mine
                });
                for e in out {
                    em.event(e);
                }
                let name = if t.desc.is_empty() { id.chars().take(8).collect() } else { t.desc };
                em.event(crate::adapters::bg_task_event_with_id("stopped", &name, true, Some(id)));
                em.background_tasks(current_agy_tasks(agy));
                true
            }
        }
    };
    stopped.then(|| json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}))
}

pub(super) fn em_carry_tasks(c: &AgyCarry) -> Vec<BackgroundTask> {
    let mut v = vec![];
    for (id, t) in &c.subs {
        if !t.done {
            let matched = c.calls.iter().find(|(_, call)| call.target_subagent.as_deref() == Some(id.as_str()));
            let fallback_desc = matched.map(|(_, call)| call.desc.as_str()).unwrap_or("");
            v.push(t.to_proto(id, matched.map(|(k, _)| k.clone()), fallback_desc));
        }
        for b in &t.lane.background {
            if !b.done && !b.is_daemon {
                v.push(b.to_proto());
            }
        }
    }
    for b in &c.bg_tasks {
        if !b.done && !b.is_daemon {
            v.push(b.to_proto());
        }
    }
    v
}

pub(super) fn current_agy_tasks(agy: &AgyState) -> Vec<BackgroundTask> {
    let mut v = em_carry_tasks(&agy.carry);
    let mut seen: HashSet<String> = v.iter().map(|t| t.id.clone()).collect();
    for id in &agy.prompt_sub_order {
        let Some(t) = agy.prompt_subs.get(id) else { continue };
        if !t.done && seen.insert(id.clone()) {
            let matched = agy
                .pending_calls
                .iter()
                .find(|(_, c)| c.target_subagent.as_deref() == Some(id.as_str()));
            let fallback_desc = matched.map(|(_, c)| c.desc.as_str()).unwrap_or("");
            v.push(t.to_proto(id, matched.map(|(k, _)| k.clone()), fallback_desc));
        }
        for b in &t.lane.background {
            if !b.done && !b.is_daemon && seen.insert(b.id.clone()) {
                v.push(b.to_proto());
            }
        }
    }
    for b in &agy.bg_tasks {
        if !b.done && !b.is_daemon && seen.insert(b.id.clone()) {
            v.push(b.to_proto());
        }
    }
    v
}

#[cfg(test)]
pub(super) fn settle_agy_bg_from_steps(agy: &mut AgyState, st: &mut State, steps: &[Value], em: &Emitter) {
    let mut out = vec![];
    let mut settled = false;
    for (idx, step) in steps.iter().enumerate().skip(agy.pre_turn_steps) {
        if is_agy_system(step) && step["status"].as_str() == Some("DONE") && agy.seen_system_steps.insert(idx) {
            settled |= settle_bg_tasks_with_system(&mut agy.bg_tasks, idx, step, &mut out, true);
            settled |= settle_bg_tasks_with_system(&mut agy.carry.bg_tasks, idx, step, &mut out, true);
        }
    }
    settled |= settle_bg_tasks_with_manage_task_steps(
        &mut agy.bg_tasks,
        &mut agy.carry.bg_tasks,
        &mut agy.seen_system_steps,
        steps,
        agy.pre_turn_steps,
        &mut out,
        true,
    );
    if !out.is_empty() || settled {
        for body in out {
            if let EventBody::ToolResult { id, .. } = &body {
                if let Some(t) = st.tools.get_mut(id) {
                    t.done = true;
                }
                agy.open_bg_calls.retain(|(x, _)| x != id);
            }
            em.event(body);
        }
        agy.carry.bg_tasks.retain(|b| !b.done);
        em.background_tasks(current_agy_tasks(agy));
    }
}

pub(super) fn take_agy_open_bg_call(
    open: &mut VecDeque<(String, String)>,
    tools: Option<&HashMap<String, ToolState>>,
    call_name: Option<&str>,
    call_args: Option<&Value>,
) -> Option<String> {
    let cn = call_name?;
    if let (Some(tools), Some(args)) = (tools, call_args) {
        let want_cmd = arg_str(&args["CommandLine"]);
        let want_sum = arg_str(&args["toolSummary"]);
        let want_prompt = arg_str(&args["Prompt"]);
        if let Some(pos) = open.iter().position(|(id, n)| {
            n.eq_ignore_ascii_case(cn)
                && tools.get(id).is_some_and(|t| {
                    t.input == *args
                        || (want_cmd.is_some() && arg_str(&t.input["CommandLine"]) == want_cmd)
                        || (want_sum.is_some() && arg_str(&t.input["toolSummary"]) == want_sum)
                        || (want_prompt.is_some() && arg_str(&t.input["Prompt"]) == want_prompt)
                })
        }) {
            return open.remove(pos).map(|(id, _)| id);
        }
    }
    open.iter()
        .position(|(_, n)| n.eq_ignore_ascii_case(cn))
        .and_then(|pos| open.remove(pos))
        .map(|(id, _)| id)
}

pub(super) fn discover_agy_bg_from_steps(agy: &mut AgyState, st: &State, steps: &[Value]) -> bool {
    let mut added = false;
    let mut open_calls: VecDeque<(String, Value)> = VecDeque::new();
    for step in steps.iter().skip(agy.pre_turn_steps) {
        if !agy_step_settled(step) {
            if step["type"].as_str() == Some("GENERIC") {
                let _ = open_calls.pop_front();
                continue;
            }
            break;
        }
        match step["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                open_calls.clear();
                for tc in step["tool_calls"].as_array().into_iter().flatten() {
                    open_calls.push_back((tc["name"].as_str().unwrap_or("").to_string(), tc["args"].clone()));
                }
            }
            "GENERIC" => {
                let call = open_calls.pop_front();
                if step["status"].as_str() == Some("RUNNING")
                    && call.as_ref().is_none_or(|(n, _)| is_agy_bg_tool(n))
                {
                    if let Some(parsed) = parse_agy_bg_task(step["content"].as_str().unwrap_or("")) {
                        if !agy.bg_tasks.iter().any(|b| b.id == parsed.id) {
                            let call_name = call.as_ref().map(|(n, _)| n.clone());
                            let call_args = call.as_ref().map(|(_, a)| a.clone());
                            let (kind, is_daemon, timer_cond, desc) = match call {
                                Some((name, args)) => agy_bg_meta(&name, &args, &parsed.description),
                                None => agy_bg_meta("", &Value::Null, &parsed.description),
                            };
                            let tc_id = take_agy_open_bg_call(
                                &mut agy.open_bg_calls,
                                Some(&st.tools),
                                call_name.as_deref(),
                                call_args.as_ref(),
                            );
                            if !is_daemon {
                                agy.bg_tasks.push(AgyBgTask {
                                    id: parsed.id,
                                    kind,
                                    description: desc,
                                    started_at: now_ms(),
                                    output_file: parsed.output_file,
                                    tc_id,
                                    is_daemon: false,
                                    timer_cond,
                                    done: false,
                                    stopped: false,
                                    announced: false,
                                    result: None,
                                    reported_at_step: None,
                                });
                                added = true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    added
}

pub(super) fn discover_agy_prompt_subagents(
    agy: &mut AgyState,
    st: &State,
    steps: &[Value],
    brain_dir: &std::path::Path,
) -> bool {
    let Some(parent_sid) = st.session_id.clone() else {
        return false;
    };
    let mut added = false;
    let start = agy.prompt_discover_step.max(agy.pre_turn_steps);
    let mut open_calls = agy.prompt_discover_open.clone();
    let mut all_settled = true;
    for (idx, step) in steps.iter().enumerate().skip(start) {
        if !agy_step_settled(step) {
            if step["type"].as_str() == Some("GENERIC") {
                let _ = open_calls.pop_front();
                all_settled = false;
                continue;
            }
            break;
        }
        match step["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                open_calls.clear();
                for tc in step["tool_calls"].as_array().into_iter().flatten() {
                    let name = tc["name"].as_str().unwrap_or("");
                    if name == "send_message" {
                        if let Some(recip) = agy_recipient(&tc["args"]) {
                            let explicit = agy.send_baselines.remove(recip);
                            if let Some((_, t)) = agy.carry.subs.iter_mut().find(|(id, _)| id == recip) {
                                if reopen_subagent_for_send(t, idx, explicit) {
                                    added = true;
                                }
                            } else if let Some(t) = agy.prompt_subs.get_mut(recip) {
                                if reopen_subagent_for_send(t, idx, explicit) {
                                    added = true;
                                }
                            } else if add_subagent_to_map(
                                &mut agy.prompt_sub_order,
                                &mut agy.prompt_subs,
                                brain_dir,
                                &parent_sid,
                                recip.to_string(),
                                explicit,
                            ) {
                                added = true;
                            }
                        }
                    }
                    open_calls.push_back((name.to_string(), tc["args"].clone()));
                }
            }
            "GENERIC" => {
                let call = open_calls.pop_front();
                let content = step["content"].as_str().unwrap_or("");
                if call.as_ref().is_none_or(|(n, a)| is_agy_spawn_tool(n, a)) {
                    for sub_id in extract_created_subagent_ids(content) {
                        if !agy.carry.subs.iter().any(|(id, _)| id == &sub_id)
                            && add_subagent_to_map(
                                &mut agy.prompt_sub_order,
                                &mut agy.prompt_subs,
                                brain_dir,
                                &parent_sid,
                                sub_id.clone(),
                                Some(0),
                            )
                        {
                            added = true;
                            bind_agy_pending_subagent_call(
                                &mut agy.pending_calls,
                                &sub_id,
                                call.as_ref().map(|(n, _)| n.as_str()),
                                call.as_ref().map(|(_, a)| a),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        if all_settled {
            agy.prompt_discover_step = idx + 1;
            agy.prompt_discover_open = open_calls.clone();
        }
    }
    added
}

fn agy_prompt_scan_start(agy: &AgyState, steps: &[Value]) -> usize {
    let user_steps = steps
        .iter()
        .enumerate()
        .skip(agy.pre_turn_steps)
        .filter(|(_, s)| s["type"].as_str() == Some("USER_INPUT"));
    if !agy.prompt_text.is_empty() {
        if let Some((idx, _)) = user_steps
            .clone()
            .find(|(_, s)| user_echo_matches(s["content"].as_str().unwrap_or(""), &agy.prompt_text))
        {
            return idx + 1;
        }
    }
    if let Some((idx, _)) = user_steps.peekable().next() {
        return idx + 1;
    }
    if agy.await_prompt_user_input {
        return steps.len();
    }
    agy.pre_turn_steps
}

fn step_matches_flushed_exact(s: &Value, rem: &str) -> bool {
    if !agy_step_settled(s) {
        return false;
    }
    match s["type"].as_str().unwrap_or("") {
        "PLANNER_RESPONSE" => {
            let c = s["content"].as_str().map(str::trim).unwrap_or("");
            !c.is_empty() && c == rem
        }
        "ERROR_MESSAGE" => {
            let raw = s["content"].as_str().map(str::trim).unwrap_or("");
            let clean = raw.strip_prefix("Error:").map(str::trim).unwrap_or(raw);
            !clean.is_empty() && (raw == rem || clean == rem)
        }
        _ => false,
    }
}

enum FlushedMatch {
    Exact(usize),
    Prefix(usize, String),
    Split(usize, Vec<usize>),
}

fn match_flushed_text_at(
    pending: &VecDeque<AgyPendingReplyEntry>,
    start: usize,
    rem: &str,
    steps: &[Value],
    cursor: usize,
) -> Option<FlushedMatch> {
    // 1. Exact match against earliest unconsumed settled PLANNER_RESPONSE or ERROR_MESSAGE.
    if let Some(idx) = steps
        .iter()
        .enumerate()
        .skip(cursor)
        .find_map(|(idx, s)| step_matches_flushed_exact(s, rem).then_some(idx))
    {
        return Some(FlushedMatch::Exact(idx));
    }

    // 2. Merged ACP flush covering two or more consecutive settled transcript replies.
    if let Some((idx, rest)) = steps.iter().enumerate().skip(cursor).find_map(|(idx, s)| {
        if s["type"].as_str() != Some("PLANNER_RESPONSE") || !agy_step_settled(s) {
            return None;
        }
        let c = s["content"].as_str().map(str::trim).unwrap_or("");
        if !c.is_empty() {
            if let Some(after) = rem.strip_prefix(c) {
                return Some((idx, after.trim_start().to_string()));
            }
        }
        None
    }) {
        return Some(FlushedMatch::Prefix(idx, rest));
    }

    // 3. Split ACP flush (e.g. mid-turn steer split one settled PLANNER_RESPONSE across multiple flushes).
    if let Some((idx, indices)) = steps.iter().enumerate().skip(cursor).find_map(|(idx, s)| {
        if s["type"].as_str() != Some("PLANNER_RESPONSE") || !agy_step_settled(s) {
            return None;
        }
        let c = s["content"].as_str().map(str::trim).unwrap_or("");
        if !c.is_empty() && c.starts_with(rem) {
            let mut left = c;
            let mut indices = Vec::new();
            for pos in start..pending.len() {
                let AgyPendingReplyEntry::Text(piece) = &pending[pos] else {
                    continue;
                };
                let p = strip_leading_agy_warnings(piece);
                if p.is_empty() {
                    indices.push(pos);
                    continue;
                }
                if let Some(after) = left.strip_prefix(p) {
                    left = after.trim_start();
                    indices.push(pos);
                    if left.is_empty() {
                        return Some((idx, indices));
                    }
                } else {
                    break;
                }
            }
        }
        None
    }) {
        return Some(FlushedMatch::Split(idx, indices));
    }

    None
}

/// Reconcile any live `Seg::Agent` replies (and mid-turn steer boundaries) flushed via ACP against
/// `steps` to advance the monotonic `flushed_reply_until` cursor, tolerating late-flushed prior
/// turns, interrupted or split mid-turn steers, merged consecutive replies, non-`DONE` settled
/// `ERROR_MESSAGE` / `PLANNER_RESPONSE` steps, and omitted `⚠` banners.
fn advance_flushed_reply_cursor(agy: &mut AgyState, steps: &[Value]) -> usize {
    let mut cursor = agy_prompt_scan_start(agy, steps).max(agy.flushed_reply_until);
    while let Some(front) = agy.pending_flushed_replies.front().cloned() {
        match front {
            AgyPendingReplyEntry::Steer(steer_text) => {
                if let Some((u_idx, _)) = steps.iter().enumerate().skip(cursor).find(|(_, s)| {
                    s["type"].as_str() == Some("USER_INPUT")
                        && user_echo_matches(s["content"].as_str().unwrap_or(""), &steer_text)
                }) {
                    agy.pending_flushed_replies.pop_front();
                    cursor = u_idx + 1;
                    continue;
                }
            }
            AgyPendingReplyEntry::Text(raw) => {
                let rem = strip_leading_agy_warnings(&raw);
                if rem.is_empty() {
                    agy.pending_flushed_replies.pop_front();
                    continue;
                }
                if rem.len() != raw.len() {
                    if let Some(AgyPendingReplyEntry::Text(slot)) =
                        agy.pending_flushed_replies.front_mut()
                    {
                        *slot = rem.to_string();
                    }
                    continue;
                }
                if let Some(m) =
                    match_flushed_text_at(&agy.pending_flushed_replies, 0, rem, steps, cursor)
                {
                    match m {
                        FlushedMatch::Exact(idx) => {
                            agy.pending_flushed_replies.pop_front();
                            cursor = idx + 1;
                        }
                        FlushedMatch::Prefix(idx, rest) => {
                            cursor = idx + 1;
                            if rest.is_empty() {
                                agy.pending_flushed_replies.pop_front();
                            } else if let Some(AgyPendingReplyEntry::Text(slot)) =
                                agy.pending_flushed_replies.front_mut()
                            {
                                *slot = rest;
                            }
                        }
                        FlushedMatch::Split(idx, indices) => {
                            for pos in indices.into_iter().rev() {
                                agy.pending_flushed_replies.remove(pos);
                            }
                            cursor = idx + 1;
                        }
                    }
                    continue;
                }
            }
        }

        // Head-of-line unblock: if `front` is an orphaned fragment (e.g. a mid-turn steer
        // interrupted the prior prompt before it settled on disk) and a later steer `USER_INPUT`
        // or settled reply already landed in `steps[cursor..]`, discard the stalled prefix.
        let unblock = (1..agy.pending_flushed_replies.len()).find_map(|pos| {
            match &agy.pending_flushed_replies[pos] {
                AgyPendingReplyEntry::Steer(steer_text) => steps
                    .iter()
                    .enumerate()
                    .skip(cursor)
                    .find(|(_, s)| {
                        s["type"].as_str() == Some("USER_INPUT")
                            && user_echo_matches(s["content"].as_str().unwrap_or(""), steer_text)
                    })
                    .map(|(u_idx, _)| (pos + 1, u_idx + 1)),
                AgyPendingReplyEntry::Text(raw) => {
                    let rem = strip_leading_agy_warnings(raw);
                    if rem.is_empty() {
                        return None;
                    }
                    match_flushed_text_at(&agy.pending_flushed_replies, pos, rem, steps, cursor)
                        .map(|_| (pos, cursor))
                }
            }
        });
        if let Some((drop_count, next_cursor)) = unblock {
            agy.pending_flushed_replies.drain(..drop_count);
            cursor = cursor.max(next_cursor);
            continue;
        }

        break;
    }
    agy.flushed_reply_until = agy.flushed_reply_until.max(cursor);
    agy.flushed_reply_until
}

/// Return the parent transcript step index of the settled `PLANNER_RESPONSE` matching the current
/// buffered live `Seg::Agent` reply (`status == "DONE"`, empty `tool_calls`), strictly after the
/// active turn's `USER_INPUT` and all previously flushed prompt replies (`flushed_reply_until`).
///
/// While Antigravity waits inside an open `session/prompt` for long-running background commands or
/// subagents, no new ACP notification arrives to flush the preceding `agent_message_chunk` segment.
/// Flushing at its exact transcript step position preserves chronological order relative to both
/// earlier and later polled `bgTask.*` / subagent notices and avoids leaving a frozen streaming
/// cursor while background work continues.
pub(super) fn find_settled_agy_prompt_reply_idx(
    agy: &mut AgyState,
    st: &State,
    steps: &[Value],
) -> Option<usize> {
    if !st.prompting || st.loading || agy.replay.is_some() {
        return None;
    }
    if st.steer_unsupported {
        agy.pending_flushed_replies
            .retain(|entry| !matches!(entry, AgyPendingReplyEntry::Steer(_)));
    }
    let cursor = advance_flushed_reply_cursor(agy, steps);
    if !agy.pending_flushed_replies.is_empty() {
        return None;
    }
    let Some((Seg::Agent, _, buf)) = st.seg.as_ref() else {
        return None;
    };
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        return None;
    }
    steps
        .iter()
        .enumerate()
        .skip(cursor)
        .find(|(_, s)| {
            s["type"].as_str() == Some("PLANNER_RESPONSE")
                && s["content"].as_str().is_some_and(|c| !c.trim().is_empty())
        })
        .filter(|(_, s)| {
            is_agy_final_reply(s) && s["content"].as_str().map(str::trim) == Some(trimmed)
        })
        .map(|(idx, _)| idx)
}

fn flush_settled_agy_prompt_reply_at(
    agy: &mut AgyState,
    st: &mut State,
    em: &Emitter,
    idx: usize,
) -> bool {
    let Some((Seg::Agent, id, text)) = st.seg.take() else {
        return false;
    };
    agy.last_reply = text.clone();
    agy.flushed_reply_until = agy.flushed_reply_until.max(idx + 1);
    em.event(EventBody::AssistantText { id, text });
    true
}

pub(super) fn poll_agy_prompt_bg_loaded(
    agy: &mut AgyState,
    st: &mut State,
    em: &Emitter,
    brain_dir: &std::path::Path,
    preloaded_subs: Option<&HashSet<String>>,
) {
    let steps = agy.parent_transcript.steps.clone();
    if let Some(reply_idx) = find_settled_agy_prompt_reply_idx(agy, st, &steps) {
        poll_agy_prompt_bg_slice(agy, st, em, brain_dir, preloaded_subs, &steps[..reply_idx], true);
        flush_settled_agy_prompt_reply_at(agy, st, em, reply_idx);
        poll_agy_prompt_bg_slice(agy, st, em, brain_dir, preloaded_subs, &steps, false);
    } else {
        poll_agy_prompt_bg_slice(agy, st, em, brain_dir, preloaded_subs, &steps, false);
    }
}

fn poll_agy_prompt_bg_slice(
    agy: &mut AgyState,
    st: &mut State,
    em: &Emitter,
    brain_dir: &std::path::Path,
    preloaded_subs: Option<&HashSet<String>>,
    steps: &[Value],
    pre_reply_slice: bool,
) {
    let Some(parent_sid) = st.session_id.clone() else {
        return;
    };
    let bg_added = discover_agy_bg_from_steps(agy, st, steps);
    let sub_added = discover_agy_prompt_subagents(agy, st, steps, brain_dir);

    let mut out = vec![];
    let mut sub_progressed = false;
    let mut bg_settled = false;
    for (idx, step) in steps.iter().enumerate().skip(agy.pre_turn_steps) {
        if !is_agy_system(step) || step["status"].as_str() != Some("DONE") {
            continue;
        }
        let content = step["content"].as_str().unwrap_or("");
        for sub_id in &agy.prompt_sub_order {
            if content.contains(&format!("sender={sub_id} ")) || content.contains(&format!("sender={sub_id}\n")) {
                if let Some(tracker) = agy.prompt_subs.get_mut(sub_id) {
                    let was_done = tracker.done;
                    if !tracker.stopped {
                        tracker.done = true;
                    }
                    sub_progressed |= !was_done && tracker.done;
                    tracker.reported_at_step = Some(tracker.reported_at_step.map_or(idx, |p| p.max(idx)));
                    if tracker.reply.is_none() {
                        tracker.reply = extract_system_message_content(content);
                    }
                }
            }
        }
        for (sub_id, tracker) in &mut agy.carry.subs {
            if content.contains(&format!("sender={sub_id} ")) || content.contains(&format!("sender={sub_id}\n")) {
                let was_done = tracker.done;
                if !tracker.stopped {
                    tracker.done = true;
                }
                sub_progressed |= !was_done && tracker.done;
                tracker.reported_at_step = Some(tracker.reported_at_step.map_or(idx, |p| p.max(idx)));
                if tracker.reply.is_none() {
                    tracker.reply = extract_system_message_content(content);
                }
            }
        }
        if agy.seen_system_steps.insert(idx) {
            bg_settled |= settle_bg_tasks_with_system(&mut agy.bg_tasks, idx, step, &mut out, true);
            bg_settled |= settle_bg_tasks_with_system(&mut agy.carry.bg_tasks, idx, step, &mut out, true);
        }
    }
    bg_settled |= settle_bg_tasks_with_manage_task_steps(
        &mut agy.bg_tasks,
        &mut agy.carry.bg_tasks,
        &mut agy.seen_system_steps,
        steps,
        agy.pre_turn_steps,
        &mut out,
        true,
    );

    // During a pre-reply slice, only poll/settle subagents whose parent SYSTEM_MESSAGE already
    // arrived before `reply_idx`; leave transcript-only completions to the post-reply full slice so
    // their notices do not jump ahead of an interim waiting reply.
    let stall_check = st.perm != "bypass";
    for sub_id in agy.prompt_sub_order.clone() {
        if let Some(tracker) = agy.prompt_subs.get_mut(&sub_id) {
            if !pre_reply_slice || tracker.reported_at_step.is_some() {
                let preloaded = preloaded_subs.is_some_and(|set| set.contains(&sub_id));
                sub_progressed |= poll_agy_subagent_tracker(tracker, &sub_id, &parent_sid, brain_dir, preloaded, stall_check, &mut out);
            }
        }
    }
    for (sub_id, tracker) in &mut agy.carry.subs {
        if !pre_reply_slice || tracker.reported_at_step.is_some() {
            let preloaded = preloaded_subs.is_some_and(|set| set.contains(sub_id));
            sub_progressed |= poll_agy_subagent_tracker(tracker, sub_id, &parent_sid, brain_dir, preloaded, stall_check, &mut out);
        }
    }

    for sub_id in &agy.prompt_sub_order {
        if let Some(tracker) = agy.prompt_subs.get_mut(sub_id) {
            if tracker.desc.is_empty() {
                if let Some(c) = agy.pending_calls.values().find(|c| c.target_subagent.as_deref() == Some(sub_id.as_str())) {
                    tracker.desc = c.desc.clone();
                }
            }
            if tracker.done && !tracker.announced && (!pre_reply_slice || tracker.reported_at_step.is_some()) {
                tracker.announced = true;
                let name = if tracker.desc.is_empty() { sub_id.chars().take(8).collect() } else { tracker.desc.clone() };
                out.push(crate::adapters::bg_task_event_with_id("completed", &name, true, Some(sub_id)));
            }
            if !pre_reply_slice || tracker.reported_at_step.is_some() {
                sync_agy_subagent_meta(em, sub_id, tracker);
            }
        }
    }
    for (sub_id, tracker) in &mut agy.carry.subs {
        if tracker.desc.is_empty() {
            if let Some(c) = agy.carry.calls.values().find(|c| c.target_subagent.as_deref() == Some(sub_id.as_str())) {
                tracker.desc = c.desc.clone();
            }
        }
        if tracker.done && !tracker.announced && (!pre_reply_slice || tracker.reported_at_step.is_some()) {
            tracker.announced = true;
            let name = if tracker.desc.is_empty() { sub_id.chars().take(8).collect() } else { tracker.desc.clone() };
            out.push(crate::adapters::bg_task_event_with_id("completed", &name, true, Some(sub_id)));
        }
        if !pre_reply_slice || tracker.reported_at_step.is_some() {
            sync_agy_subagent_meta(em, sub_id, tracker);
        }
    }

    flush_ready_calls_with(
        &agy.prompt_sub_order,
        |sid| agy.prompt_subs.get(sid),
        &mut agy.pending_calls,
        &mut out,
        false,
        pre_reply_slice,
    );
    if !agy.carry.calls.is_empty() {
        let carry_order: Vec<String> = agy.carry.subs.iter().map(|(id, _)| id.clone()).collect();
        flush_ready_calls_with(
            &carry_order,
            |sid| agy.carry.subs.iter().find(|(id, _)| id == sid).map(|(_, t)| t),
            &mut agy.carry.calls,
            &mut out,
            false,
            pre_reply_slice,
        );
    }

    if !out.is_empty() || bg_added || bg_settled || sub_added || sub_progressed {
        for body in out {
            if let EventBody::ToolResult { id, .. } = &body {
                if let Some(t) = st.tools.get_mut(id) {
                    t.done = true;
                }
                agy.open_bg_calls.retain(|(x, _)| x != id);
            }
            em.event(body);
        }
        agy.carry.bg_tasks.retain(|b| !b.done);
        em.background_tasks(current_agy_tasks(agy));
    }
}

pub(super) fn apply_agy_prompt_bg_batch(
    agy: &mut AgyState,
    st: &mut State,
    em: &Emitter,
    batch: AgyRefreshBatch,
) -> bool {
    if !st.prompting || agy.watch.is_some() || agy.prompt_gen != batch.prompt_gen {
        return false;
    }
    let now = tokio::time::Instant::now();
    agy.parent_transcript.apply_delta(batch.parent, now);
    let mut preloaded_subs = HashSet::new();
    for (sub_id, delta) in batch.subs {
        if let Some(tracker) = agy.prompt_subs.get_mut(&sub_id) {
            if tracker.transcript.apply_delta_checked(delta, now).1 {
                preloaded_subs.insert(sub_id);
            }
        } else if let Some((_, tracker)) = agy.carry.subs.iter_mut().find(|(id, _)| id == &sub_id) {
            if tracker.transcript.apply_delta_checked(delta, now).1 {
                preloaded_subs.insert(sub_id);
            }
        }
    }
    poll_agy_prompt_bg_loaded(agy, st, em, &batch.brain_dir, Some(&preloaded_subs));
    true
}

pub(super) fn apply_agy_watch_batch(
    agy: &mut AgyState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    batch: AgyRefreshBatch,
) -> (bool, Option<Value>) {
    if agy.watch.is_none()
        || agy.prompt_gen != batch.prompt_gen
        || agy.watch_gen != batch.watch_gen
    {
        return (false, None);
    }
    let now = tokio::time::Instant::now();
    let mut preloaded_subs = HashSet::new();
    let preloaded_parent = {
        let Some(watch) = agy.watch.as_mut() else {
            return (false, None);
        };
        let (_, parent_ok) = watch.parent.apply_delta_checked(batch.parent, now);
        for (sub_id, delta) in batch.subs {
            if let Some(tracker) = watch.subagents.get_mut(&sub_id) {
                if tracker.transcript.apply_delta_checked(delta, now).1 {
                    preloaded_subs.insert(sub_id);
                }
            }
        }
        parent_ok
    };
    let req = poll_agy_watch_with_cache(agy, st, spec, em, preloaded_parent, Some(&preloaded_subs));
    (true, req)
}

pub(super) fn apply_agy_idle_batch(
    agy: &mut AgyState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    batch: AgyRefreshBatch,
) -> Option<Value> {
    if !agy.enabled
        || st.prompting
        || st.loading
        || agy.watch.is_some()
        || !st.queue.is_empty()
        || agy.prompt_gen != batch.prompt_gen
        || agy.watch_gen != batch.watch_gen
        || st.pending.values().any(|p| {
            matches!(
                p,
                Pending::PostWatchSync | Pending::Session | Pending::Load | Pending::Resume | Pending::Prompt
            )
        })
    {
        return None;
    }
    let now = tokio::time::Instant::now();
    let changed = agy.parent_transcript.apply_delta(batch.parent, now);
    poll_agy_idle_transcript_with_change(agy, st, spec, em, &batch.brain_dir, changed)
}

pub(super) fn poll_agy_prompt_bg(agy: &mut AgyState, st: &mut State, em: &Emitter) {
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let dir = agy_brain_dir();
    let _ = agy.parent_transcript.refresh(&dir, sid);
    poll_agy_prompt_bg_loaded(agy, st, em, &dir, None);
}

pub(super) fn settle_agy_prompt_bg(agy: &mut AgyState, st: &mut State, em: &Emitter) {
    settle_agy_prompt_bg_with_dir(agy, st, em, &agy_brain_dir());
}

pub(super) fn settle_agy_prompt_bg_with_dir(
    agy: &mut AgyState,
    st: &mut State,
    em: &Emitter,
    brain_dir: &std::path::Path,
) {
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let _ = agy.parent_transcript.refresh(brain_dir, sid);
    poll_agy_prompt_bg_loaded(agy, st, em, brain_dir, None);
    agy.carry.bg_tasks.retain(|b| !b.done);
    em.background_tasks(current_agy_tasks(agy));
}

pub(super) fn agy_needs_watch_after_prompt(
    agy: &mut AgyState,
    steps: &[Value],
    meta_err: bool,
    limit_left: bool,
    cancelled: bool,
) -> bool {
    let wake_from = agy.wake_from;
    agy.carry.subs.retain(|(_, t)| !t.done || (!t.stopped && !agy_step_handled_before(steps, t.reported_at_step, wake_from)));
    agy.carry
        .bg_tasks
        .retain(|b| !b.done || (!b.is_daemon && !b.stopped && b.timer_cond.is_none() && !agy_step_handled_before(steps, b.reported_at_step, wake_from)));
    if !agy.carry.is_empty() {
        return true;
    }
    if meta_err || limit_left || cancelled {
        return false;
    }
    if !agy.pending_calls.is_empty() || !agy.open_bg_calls.is_empty() {
        return true;
    }
    if agy
        .prompt_subs
        .values()
        .any(|t| !t.done || (!t.stopped && !agy_step_handled_before(steps, t.reported_at_step, wake_from)))
    {
        return true;
    }
    if agy
        .bg_tasks
        .iter()
        .any(|b| !b.is_daemon && (!b.done || (!b.stopped && b.timer_cond.is_none() && !agy_step_handled_before(steps, b.reported_at_step, wake_from))))
    {
        return true;
    }
    if steps.iter().skip(wake_from).any(is_agy_wakeup) {
        return true;
    }
    let mut stopped_subs: HashSet<String> = agy
        .prompt_subs
        .iter()
        .filter(|(_, t)| t.stopped)
        .map(|(id, _)| id.clone())
        .collect();
    for (id, t) in &agy.carry.subs {
        if t.stopped {
            stopped_subs.insert(id.clone());
        }
    }
    let mut stopped_bg: HashSet<String> = agy
        .bg_tasks
        .iter()
        .filter(|b| b.stopped)
        .map(|b| b.id.clone())
        .collect();
    for b in &agy.carry.bg_tasks {
        if b.stopped {
            stopped_bg.insert(b.id.clone());
        }
    }
    has_pending_agy_async_steps_with_stopped(steps, agy.pre_turn_steps, &stopped_subs, &stopped_bg)
}

pub(super) fn agy_resume_req(watch: &AgyWatch, spec: &StartSpec, next_id: &mut u64, pending: &mut HashMap<u64, Pending>) -> Value {
    // agy only marks steps it streamed as seen; resuming moves that mark past the wakeup turn, so the
    // next prompt doesn't replay it (session/resume sends no history)
    *next_id += 1;
    pending.insert(*next_id, Pending::PostWatchSync);
    json!({
        "jsonrpc": "2.0",
        "id": *next_id,
        "method": "session/resume",
        "params": {"sessionId": watch.parent_sid, "cwd": spec.cwd.display().to_string(), "mcpServers": spec.mcp_servers}
    })
}

pub(super) fn remember_agy_wake_progress(agy: &mut AgyState, watch: &AgyWatch) {
    agy.wake_from = agy.wake_from.max(watch.wake_from).max(watch.emitted_until);
    agy.last_streamed_steps = agy.last_streamed_steps.max(watch.prompt_flushed_until);
    agy.pending_flush = watch.pending_flush.clone();
    if watch.grace_expired {
        if let Some(wi) = watch.wakeup_msg_idx {
            agy.wake_from = agy.wake_from.max(wi + 1);
        }
    }
}

pub(super) fn agy_wake_end(watch: &AgyWatch) -> EventBody {
    let reason = if watch.wake_failed { "error" } else { "end_turn" };
    EventBody::TurnEnd { stop_reason: Some(reason.into()), model: None }
}

pub(super) fn poll_agy_watch(agy: &mut AgyState, st: &mut State, spec: &StartSpec, em: &Emitter) -> Option<Value> {
    poll_agy_watch_with_cache(agy, st, spec, em, false, None)
}

pub(super) fn poll_agy_watch_with_cache(
    agy: &mut AgyState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    preloaded_parent: bool,
    preloaded_subs: Option<&HashSet<String>>,
) -> Option<Value> {
    let mut watch = agy.watch.take()?;
    if !st.perms.is_empty() || !st.elicits.is_empty() {
        watch.started_at = tokio::time::Instant::now();
        watch.all_subagents_done_at = None;
        if watch.wakeup_seen_at.is_some() {
            watch.wakeup_seen_at = Some(tokio::time::Instant::now());
        }
        watch.reopened |= watch.detached;
    }
    let step = step_agy_watch_with_cache(&mut watch, spec, em, &mut st.next_id, &mut st.pending, preloaded_parent, preloaded_subs);
    mark_watch_settled(agy, st, Some(spec), em, &mut watch);
    match step {
        AgyStep::Wait => {
            agy.watch = Some(watch);
            None
        }
        AgyStep::CycleEnd => {
            remember_agy_wake_progress(agy, &watch);
            if watch.reopened {
                watch.reopened = false;
                if st.queue.is_empty() {
                    em.event(agy_wake_end(&watch));
                }
            }
            watch.wake = false;
            watch.wake_failed = false;
            agy.watch = Some(watch);
            None
        }
        AgyStep::Done(req) => {
            remember_agy_wake_progress(agy, &watch);
            agy.preserve_parent_from(&mut watch);
            // A queued prompt can start before the resume RPC is acknowledged or after it fails.
            agy.carry.unresumed_items.append(&mut watch.unresumed_items);
            if !watch.detached {
                st.prompting = false;
                if st.queue.is_empty() {
                    em.event(EventBody::TurnEnd { stop_reason: watch.stop_reason, model: None });
                }
            } else if watch.reopened {
                if st.queue.is_empty() {
                    em.event(agy_wake_end(&watch));
                }
            }
            req
        }
    }
}

/// Passive metadata-only poll when agy is idle (no active watch or watch_active lock), catching
/// detached cron wakeups, late daemon exit wakeups, or delayed replies on agy 1.5.7.
#[cfg(test)]
pub(super) fn poll_agy_idle_transcript(
    agy: &mut AgyState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    brain_dir: impl FnOnce() -> PathBuf,
) -> Option<Value> {
    if !agy.enabled
        || st.prompting
        || st.loading
        || agy.watch.is_some()
        || !st.queue.is_empty()
        || st.pending.values().any(|p| {
            matches!(
                p,
                Pending::PostWatchSync | Pending::Session | Pending::Load | Pending::Resume | Pending::Prompt
            )
        })
    {
        return None;
    }
    let sid = st.session_id.as_deref()?;
    let dir = brain_dir();
    let changed = agy.parent_transcript.has_changed(&dir, sid);
    let flush_expired = agy
        .pending_flush
        .as_ref()
        .is_some_and(|pf| pf.finished_at.elapsed() >= AGY_PROMPT_FLUSH_GRACE);
    if !changed && !flush_expired {
        return None;
    }
    if changed {
        let _ = agy.parent_transcript.refresh(&dir, sid);
    }
    poll_agy_idle_transcript_with_change(agy, st, spec, em, &dir, changed)
}

pub(super) fn poll_agy_idle_transcript_with_change(
    agy: &mut AgyState,
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    dir: &std::path::Path,
    changed: bool,
) -> Option<Value> {
    if !agy.enabled
        || st.prompting
        || st.loading
        || agy.watch.is_some()
        || !st.queue.is_empty()
        || st.pending.values().any(|p| {
            matches!(
                p,
                Pending::PostWatchSync | Pending::Session | Pending::Load | Pending::Resume | Pending::Prompt
            )
        })
    {
        return None;
    }
    let sid = st.session_id.as_deref()?;
    let flush_expired = agy
        .pending_flush
        .as_ref()
        .is_some_and(|pf| pf.finished_at.elapsed() >= AGY_PROMPT_FLUSH_GRACE);
    if !changed && !flush_expired {
        return None;
    }
    let steps = agy.parent_transcript.steps.clone();
    let (waiting, late_usage) = reconcile_agy_prompt_flush(
        &mut agy.pending_flush,
        &steps,
        &mut agy.wake_from,
        Some(&mut agy.last_streamed_steps),
    );
    if let Some(usage) = late_usage {
        em.event(EventBody::Usage { usage });
    }
    if waiting {
        return None;
    }
    let tail = steps.get(agy.wake_from..)?;
    let has_activity = tail.iter().any(|s| {
        s["type"].as_str() == Some("PLANNER_RESPONSE")
            || (is_agy_wakeup(s) && s["status"].as_str() == Some("DONE") && !is_agy_low_priority_system(s))
    });
    if !has_activity {
        return None;
    }
    let mut watch = AgyWatch::new(
        sid.to_string(),
        dir.to_path_buf(),
        agy.wake_from,
        agy.wake_from,
        None,
        std::mem::take(&mut agy.pending_calls),
        std::mem::take(&mut agy.send_baselines),
        st.perm != "bypass",
    )
    .with_open_bg_calls(std::mem::take(&mut agy.open_bg_calls))
    .with_pending_flush(agy.pending_flush.take())
    .with_parent_transcript(agy.parent_transcript.clone());
    watch.adopt(std::mem::take(&mut agy.carry));
    watch.adopt_bg(
        std::mem::take(&mut agy.bg_tasks),
        std::mem::take(&mut agy.seen_system_steps),
    );
    watch.detached = true;
    agy.install_watch(watch);
    poll_agy_watch_with_cache(agy, st, spec, em, true, None)
}

/// Advance the Antigravity subagent + background-task + parent-wakeup watch by one tick
pub(super) fn step_agy_watch(
    watch: &mut AgyWatch,
    spec: &StartSpec,
    em: &Emitter,
    next_id: &mut u64,
    pending: &mut HashMap<u64, Pending>,
) -> AgyStep {
    step_agy_watch_with_cache(watch, spec, em, next_id, pending, false, None)
}

pub(super) fn step_agy_watch_with_cache(
    watch: &mut AgyWatch,
    spec: &StartSpec,
    em: &Emitter,
    next_id: &mut u64,
    pending: &mut HashMap<u64, Pending>,
    preloaded_parent: bool,
    preloaded_subs: Option<&HashSet<String>>,
) -> AgyStep {
    let step = step_agy_watch_inner(watch, spec, next_id, pending, preloaded_parent, preloaded_subs);
    let done = matches!(step, AgyStep::Done(_));
    if done {
        // Close whatever is still open (Task calls without a report, subagent tool calls without a result)
        finish_agy_watch(watch);
    }
    watch.flush_out(em);
    // Keep watch_active true across the gap between the last task finishing and the parent's wakeup turn so
    // deferred restarts / idle release / host account switches don't kill agy before it can wake up.
    em.watch_active(!done);
    em.background_tasks(if done { vec![] } else { watch.tasks() });
    step
}

pub(super) fn step_agy_watch_inner(
    watch: &mut AgyWatch,
    spec: &StartSpec,
    next_id: &mut u64,
    pending: &mut HashMap<u64, Pending>,
    preloaded_parent: bool,
    preloaded_subs: Option<&HashSet<String>>,
) -> AgyStep {
    use std::time::Duration;
    /// Give up on subagents/tasks whose transcripts (and the parent's) haven't moved for this long
    const IDLE_TIMEOUT: Duration = Duration::from_secs(1800);
    const DISCOVER_GRACE: Duration = Duration::from_secs(3);
    const WAKEUP_GRACE: Duration = Duration::from_secs(20);
    /// Upper bound for waiting on the first PLANNER_RESPONSE after a wakeup SYSTEM_MESSAGE arrives
    const WAKEUP_START_TIMEOUT: Duration = Duration::from_secs(300);

    let parent_steps = if preloaded_parent {
        watch.parent.changed_at.get_or_insert(tokio::time::Instant::now());
        watch.parent.steps.clone()
    } else {
        watch.parent.refresh(&watch.brain_dir, &watch.parent_sid)
    };
    let mut flushed_until = watch.prompt_flushed_until;
    let (waiting_prompt_flush, late_usage) =
        reconcile_agy_prompt_flush(&mut watch.pending_flush, &parent_steps, &mut watch.wake_from, Some(&mut flushed_until));
    if let Some(usage) = late_usage {
        watch.out.push(EventBody::Usage { usage });
    }
    watch.prompt_flushed_until = watch.prompt_flushed_until.max(flushed_until);
    watch.next_parent_emit_step = watch.next_parent_emit_step.max(watch.wake_from);
    let idle_for = || {
        watch
            .subagents
            .values()
            .filter_map(|t| t.transcript.changed_at)
            .chain(watch.parent.changed_at)
            .chain(watch.last_acp_activity)
            .chain(std::iter::once(watch.started_at))
            .max()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    };
    let timed_out = idle_for() >= IDLE_TIMEOUT;

    // 1. Discover newly spawned subagents and background tasks from parent transcript steps since pre_turn_steps
    let mut manage_notices: Vec<(usize, AgyTaskNotice)> = Vec::new();
    while watch.next_parent_discover_step < parent_steps.len() {
        let step_idx = watch.next_parent_discover_step;
        let step = &parent_steps[step_idx];
        if !agy_step_settled(step) {
            break;
        }
        match step["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                watch.discover_open.clear();
                for tc in step["tool_calls"].as_array().into_iter().flatten() {
                    let name = tc["name"].as_str().unwrap_or("");
                    if name == "send_message" {
                        if let Some(recip) = agy_recipient(&tc["args"]) {
                            if let Some(t) = watch.subagents.get_mut(recip) {
                                if reopen_subagent_for_send(t, step_idx, None) {
                                    watch.all_subagents_done_at = None;
                                }
                            } else {
                                watch.add_subagent(recip.to_string(), None);
                            }
                        }
                    }
                    watch.discover_open.push_back((name.to_string(), tc["args"].clone()));
                }
            }
            "GENERIC" => {
                let call = watch.discover_open.pop_front();
                let content = step["content"].as_str().unwrap_or("");
                if call.as_ref().is_none_or(|(n, a)| is_agy_spawn_tool(n, a)) {
                    for sub_id in extract_created_subagent_ids(content) {
                        watch.add_subagent(sub_id.clone(), Some(0));
                        bind_agy_pending_subagent_call(
                            &mut watch.pending_calls,
                            &sub_id,
                            call.as_ref().map(|(n, _)| n.as_str()),
                            call.as_ref().map(|(_, a)| a),
                        );
                    }
                }
                if step["status"].as_str() == Some("RUNNING")
                    && call.as_ref().is_none_or(|(n, _)| is_agy_bg_tool(n))
                {
                    if let Some(parsed) = parse_agy_bg_task(content) {
                        if !watch.bg_tasks.iter().any(|b| b.id == parsed.id) {
                            let call_name = call.as_ref().map(|(n, _)| n.clone());
                            let (kind, is_daemon, timer_cond, desc) = match call {
                                Some((name, args)) => agy_bg_meta(&name, &args, &parsed.description),
                                None => agy_bg_meta("", &Value::Null, &parsed.description),
                            };
                            let tc_id = take_agy_open_bg_call(&mut watch.open_bg_calls, None, call_name.as_deref(), None);
                            if !is_daemon {
                                watch.add_bg_task(AgyBgTask {
                                    id: parsed.id,
                                    kind,
                                    description: desc,
                                    started_at: now_ms(),
                                    output_file: parsed.output_file,
                                    tc_id,
                                    is_daemon: false,
                                    timer_cond,
                                    done: false,
                                    stopped: false,
                                    announced: false,
                                    result: None,
                                    reported_at_step: None,
                                });
                            }
                        }
                    }
                } else if let Some(notice) = parse_agy_manage_task_terminal(
                    step,
                    call.as_ref().map(|(n, a)| (n.as_str(), a)),
                ) {
                    manage_notices.push((step_idx, notice));
                }
            }
            _ => {}
        }
        watch.next_parent_discover_step += 1;
    }

    // 2. Poll each subagent's own transcript for live tool calls, results, and final reply
    let parent_sid = watch.parent_sid.clone();
    for sub_id in watch.subagent_order.clone() {
        let Some(tracker) = watch.subagents.get_mut(&sub_id) else { continue };
        let preloaded = preloaded_subs.is_some_and(|set| set.contains(&sub_id));
        poll_agy_subagent_tracker(
            tracker,
            &sub_id,
            &parent_sid,
            &watch.brain_dir,
            preloaded,
            watch.stall_check,
            &mut watch.out,
        );
    }

    // 3. Check parent transcript for SYSTEM_MESSAGE notifications from finished subagent(s) and background tasks
    let mut first_wakeup: Option<usize> = None;
    for (idx, step) in parent_steps.iter().enumerate().skip(watch.pre_turn_steps) {
        if !is_agy_system(step) || step["status"].as_str() != Some("DONE") {
            continue;
        }
        let content = step["content"].as_str().unwrap_or("");
        for sub_id in &watch.subagent_order {
            // `sender=<sub>` but not `sender=<sub>/task-N` (a background command of the subagent)
            if content.contains(&format!("sender={sub_id} ")) || content.contains(&format!("sender={sub_id}\n")) {
                if let Some(tracker) = watch.subagents.get_mut(sub_id) {
                    if !tracker.stopped {
                        tracker.done = true;
                    }
                    tracker.reported_at_step = Some(tracker.reported_at_step.map_or(idx, |p| p.max(idx)));
                    if tracker.reply.is_none() {
                        tracker.reply = extract_system_message_content(content);
                    }
                }
            }
        }
        if watch.seen_system_steps.insert(idx) {
            settle_bg_tasks_with_system(&mut watch.bg_tasks, idx, step, &mut watch.out, true);
        }
        if !waiting_prompt_flush && idx >= watch.wake_from && is_agy_wakeup(step) {
            first_wakeup.get_or_insert(idx);
            if watch.wakeup_msg_idx.is_none_or(|prev| idx > prev) {
                watch.wakeup_msg_idx = Some(idx);
                watch.wakeup_seen_at = Some(tokio::time::Instant::now());
                watch.wakeup_stable_ticks = 0;
            }
        }
    }
    for (idx, notice) in manage_notices {
        if watch.seen_system_steps.insert(idx) {
            settle_bg_tasks_with_notice(&mut watch.bg_tasks, Some(idx), &notice, true, &mut watch.out, true);
        }
    }

    // A line for each subagent that finished, like Claude's background task notices (format parsed by ChatView)
    let _ = watch.tasks();
    for id in watch.subagent_order.clone() {
        if let Some(t) = watch.subagents.get_mut(&id).filter(|t| t.done && !t.announced) {
            t.announced = true;
            let name = if t.desc.is_empty() { id.chars().take(8).collect() } else { t.desc.clone() };
            watch.out.push(crate::adapters::bg_task_event_with_id("completed", &name, true, Some(&id)));
        }
    }

    flush_ready_pending_calls(watch, false);

    if watch.cycle_start.is_none() {
        let first_planner = if waiting_prompt_flush {
            None
        } else {
            parent_steps
                .iter()
                .enumerate()
                .skip(watch.wake_from)
                .find(|(_, s)| s["type"].as_str() == Some("PLANNER_RESPONSE"))
                .map(|(idx, _)| idx)
        };
        let start = match (first_planner, first_wakeup) {
            (Some(p), Some(w)) => Some(if p < w { p } else { w + 1 }),
            (Some(p), None) => Some(p),
            (None, Some(w)) => Some(w + 1),
            (None, None) => None,
        };
        if let Some(start) = start {
            watch.cycle_start = Some(start);
            watch.next_parent_emit_step = watch.next_parent_emit_step.max(start);
        }
    }

    let is_terminal_planner = |s: &Value| {
        is_agy_final_reply(s)
            || (s["type"] == "PLANNER_RESPONSE"
                && matches!(s["status"].as_str(), Some("ERROR" | "INVALID"))
                && s["tool_calls"].as_array().is_none_or(|a| a.is_empty()))
    };

    // 4. Stream & capture parent's reactive wakeup turn once SYSTEM_MESSAGE or detached PLANNER_RESPONSE arrives
    let mut has_planner_after_latest = false;
    let mut mid_turn = false;
    let mut pending_wakeups_all_low = false;
    if let Some(cycle_start) = watch.cycle_start {
        let cycle_steps = parent_steps.get(cycle_start..).unwrap_or(&[]);
        let has_planner_in_cycle = cycle_steps.iter().any(|s| s["type"] == "PLANNER_RESPONSE");
        // Only reopen for a new parent wakeup. Delayed ACP chunks from a completed step can
        // re-arm the watch, but cannot reopen that step or create an unmatched live buffer.
        watch.wake |= has_planner_in_cycle || watch.last_acp_activity.is_some();
        while watch.next_parent_emit_step < parent_steps.len() {
            let step_idx = watch.next_parent_emit_step;
            let step = &parent_steps[step_idx];
            if !agy_step_settled(step) {
                watch.preview_reply(step, step_idx);
                watch.wakeup_stable_ticks = 0;
                break;
            }
            let emitted = match step["type"].as_str().unwrap_or("") {
                "PLANNER_RESPONSE" => {
                    if let Some(usage) = agy_step_usage(step) {
                        watch.out.push(EventBody::Usage { usage });
                    }
                    if let Some(thinking) = step["thinking"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        watch.unresumed_items.push_back(AgyWakeReplayItem::Thinking(thinking.to_string()));
                        watch.out.push(EventBody::Thinking { id: watch.thinking_id(step, step_idx), text: thinking.to_string() });
                    }
                    for (tc_idx, tc) in step["tool_calls"].as_array().into_iter().flatten().enumerate() {
                        let tc_name = tc["name"].as_str().unwrap_or("tool");
                        let tc_args = tc["args"].clone();
                        let tc_id = tc["id"].as_str().map(str::to_string).unwrap_or_else(|| format!("agy-wake:{}:{}:{}", watch.parent_sid, step_idx, tc_idx));
                        watch.unresumed_items.push_back(AgyWakeReplayItem::Tool { name: tc_name.to_string(), input: tc_args.clone() });
                        watch.out.push(EventBody::ToolCall { id: tc_id.clone(), name: tc_name.to_string(), title: tc_name.to_string(), input: tc_args.clone(), diffs: vec![] });
                        if is_agy_subagent_tool(tc_name, &tc_args) {
                            let target = agy_recipient(&tc_args).map(str::to_string);
                            watch.next_call_seq += 1;
                            let seq = watch.next_call_seq;
                            watch.pending_calls.insert(tc_id, AgyPendingCall { seq, name: tc_name.to_string(), target_subagent: target.clone(), desc: agy_task_desc(&tc_args), input: tc_args.clone() });
                            if let Some(recip) = target {
                                if let Some(t) = watch.subagents.get_mut(&recip) {
                                    if reopen_subagent_for_send(t, step_idx, None) {
                                        watch.all_subagents_done_at = None;
                                    }
                                } else {
                                    watch.add_subagent(recip, None);
                                }
                            }
                            // Its GENERIC step ("Message sent" / "Created the following subagent") isn't a shown result
                            watch.parent_lane.skip += 1;
                        } else {
                            watch.parent_lane.push_open(tc_id, tc_name.to_string(), tc_args);
                        }
                    }
                    if let Some(text) = step["content"].as_str().filter(|s| !s.trim().is_empty()) {
                        watch.unresumed_items.push_back(AgyWakeReplayItem::Assistant(text.trim().to_string()));
                        watch.out.push(EventBody::AssistantText { id: watch.reply_id(step, step_idx), text: text.to_string() });
                    }
                    true
                }
                "GENERIC" => {
                    let content = step["content"].as_str().unwrap_or("");
                    if watch.parent_lane.skip > 0 || watch.parent_lane.open.is_empty() {
                        for sub_id in extract_created_subagent_ids(content) {
                            bind_agy_pending_subagent_call(&mut watch.pending_calls, &sub_id, None, None);
                            watch.add_subagent(sub_id, Some(0));
                        }
                    }
                    if watch.parent_lane.skip > 0 {
                        watch.parent_lane.skip -= 1;
                    } else if let Some(call) = (!watch.parent_lane.open.is_empty()).then(|| watch.parent_lane.open.remove(0)) {
                        if step["status"].as_str() == Some("RUNNING") && is_agy_bg_tool(&call.name) {
                            if let Some(parsed) = parse_agy_bg_task(content) {
                                let (kind, is_daemon, timer_cond, desc) = agy_bg_meta(&call.name, &call.args, &parsed.description);
                                if is_daemon {
                                    let out = clean_agy_generic_output(content, step["media"].as_array());
                                    watch.out.push(EventBody::ToolResult { id: call.id, output: crate::util::truncate(&out, 64 * 1024), is_error: false });
                                } else if let Some(b) = watch.bg_tasks.iter_mut().find(|b| b.id == parsed.id) {
                                    if b.done {
                                        let (out, is_error) = b.result.clone().unwrap_or_default();
                                        watch.out.push(EventBody::ToolResult { id: call.id, output: out, is_error });
                                    } else {
                                        b.tc_id.get_or_insert(call.id);
                                    }
                                } else {
                                    watch.add_bg_task(AgyBgTask {
                                        id: parsed.id,
                                        kind,
                                        description: desc,
                                        started_at: now_ms(),
                                        output_file: parsed.output_file,
                                        tc_id: Some(call.id),
                                        is_daemon: false,
                                        timer_cond,
                                        done: false,
                                        stopped: false,
                                        announced: false,
                                        result: None,
                                        reported_at_step: None,
                                    });
                                }
                            } else {
                                let out = clean_agy_generic_output(content, step["media"].as_array());
                                watch.out.push(EventBody::ToolResult { id: call.id, output: crate::util::truncate(&out, 64 * 1024), is_error: false });
                            }
                        } else {
                            let out = clean_agy_generic_output(content, step["media"].as_array());
                            watch.out.push(EventBody::ToolResult {
                                id: call.id,
                                output: crate::util::truncate(&out, 64 * 1024),
                                is_error: matches!(step["status"].as_str(), Some("ERROR" | "INVALID")),
                            });
                        }
                    }
                    true
                }
                "CHECKPOINT" => {
                    if is_agy_checkpoint(step) {
                        if let Some(usage) = agy_step_usage(step) {
                            watch.out.push(EventBody::Usage { usage });
                        }
                        let pre_tokens = agy_last_step_tokens(&parent_steps[..step_idx])
                            .or_else(|| agy_step_input_tokens(step));
                        let post_tokens = agy_post_checkpoint_tokens(&parent_steps[step_idx + 1..]);
                        watch.out.push(EventBody::Compact {
                            phase: "done".into(),
                            trigger: Some("auto".into()),
                            pre_tokens,
                            post_tokens,
                            duration_ms: None,
                        });
                        watch.compacted = true;
                        true
                    } else {
                        false
                    }
                }
                "SYSTEM_MESSAGE" => false,
                _ => false,
            };
            watch.next_parent_emit_step += 1;
            watch.wakeup_stable_ticks = 0;
            if emitted {
                watch.wake = true;
                watch.emitted_until = watch.emitted_until.max(step_idx + 1);
            }
        }

        let after_latest_wakeup = match watch.wakeup_msg_idx {
            Some(wi) if wi + 1 >= cycle_start => parent_steps.get(wi + 1..).unwrap_or(&[]),
            _ => cycle_steps,
        };
        has_planner_after_latest = after_latest_wakeup.iter().any(|s| s["type"] == "PLANNER_RESPONSE");
        let last_in_cycle = cycle_steps.iter().rev().find(|step| !is_agy_system(step));
        mid_turn = has_planner_in_cycle && !last_in_cycle.is_some_and(is_terminal_planner);
        let pending_start = if has_planner_in_cycle {
            cycle_start + cycle_steps.iter().rposition(|s| s["type"] == "PLANNER_RESPONSE").unwrap() + 1
        } else {
            watch.wake_from
        };
        let mut pending_wakeups = parent_steps
            .get(pending_start..)
            .unwrap_or(&[])
            .iter()
            .filter(|s| is_agy_wakeup(s) && s["status"].as_str() == Some("DONE"))
            .peekable();
        pending_wakeups_all_low = pending_wakeups.peek().is_some() && pending_wakeups.all(is_agy_low_priority_system);

        let all_done = watch.subagents.values().all(|t| t.done) && watch.bg_tasks.iter().all(|b| b.done);
        let last_after_latest = after_latest_wakeup.iter().rev().find(|step| !is_agy_system(step));
        let failed = last_after_latest.is_some_and(|s| {
            s["type"] == "PLANNER_RESPONSE"
                && matches!(s["status"].as_str(), Some("ERROR" | "INVALID"))
                && s["tool_calls"].as_array().is_none_or(|a| a.is_empty())
        });
        let last_is_final_planner = failed || last_after_latest.is_some_and(is_agy_final_reply);
        if has_planner_after_latest && last_is_final_planner && !watch.parent_lane.busy() && watch.next_parent_emit_step == parent_steps.len() {
            watch.wakeup_stable_ticks += 1;
            if watch.wakeup_stable_ticks >= 2 {
                watch.wake_failed = failed;
                if all_done {
                    flush_ready_pending_calls(watch, true);
                    return AgyStep::Done(Some(agy_resume_req(watch, spec, next_id, pending)));
                }
                // Another background task or subagent is still running: close this intermediate wakeup cycle and keep watching
                watch.wake_from = parent_steps.len();
                watch.cycle_start = None;
                watch.wakeup_msg_idx = None;
                watch.wakeup_seen_at = None;
                watch.next_parent_emit_step = parent_steps.len();
                watch.wakeup_stable_ticks = 0;
                watch.all_subagents_done_at = None;
                watch.last_acp_activity = None;
                watch.preview = None;
                return AgyStep::CycleEnd;
            }
            return AgyStep::Wait;
        }
    }

    if watch.subagents.is_empty() && watch.bg_tasks.is_empty() && watch.cycle_start.is_none() && !watch.reopened {
        let expired = match watch.last_acp_activity {
            Some(activity) => activity.elapsed() >= WAKEUP_GRACE,
            None => watch.started_at.elapsed() >= DISCOVER_GRACE,
        };
        return if expired {
            let need_resume = !watch.unresumed_items.is_empty();
            AgyStep::Done(need_resume.then(|| agy_resume_req(watch, spec, next_id, pending)))
        } else {
            AgyStep::Wait
        };
    }

    // 5. Wait until all tracked subagents and background tasks are finished
    if !watch.subagents.values().all(|t| t.done) || !watch.bg_tasks.iter().all(|b| b.done) {
        return if timed_out {
            watch.wake_failed = true;
            AgyStep::Done(None)
        } else {
            AgyStep::Wait
        };
    }

    if !waiting_prompt_flush
        && watch.cycle_start.is_none()
        && watch.pending_calls.is_empty()
        && watch.open_bg_calls.is_empty()
        && watch.last_acp_activity.is_none()
        && !watch.reopened
        && (!watch.subagents.is_empty() || !watch.bg_tasks.is_empty())
        && watch.subagents.values().all(|t| t.stopped || agy_step_handled_before(&parent_steps, t.reported_at_step, watch.wake_from))
        && watch.bg_tasks.iter().all(|b| b.is_daemon || b.stopped || b.timer_cond.is_some() || agy_step_handled_before(&parent_steps, b.reported_at_step, watch.wake_from))
    {
        let need_resume = !watch.unresumed_items.is_empty();
        return AgyStep::Done(need_resume.then(|| agy_resume_req(watch, spec, next_id, pending)));
    }

    if waiting_prompt_flush {
        return AgyStep::Wait;
    }

    let done_at = *watch.all_subagents_done_at.get_or_insert_with(tokio::time::Instant::now);

    // A real wakeup message can precede the first model step by more than WAKEUP_GRACE (e.g. a slow model call).
    // Wait up to WAKEUP_START_TIMEOUT from when the latest wakeup arrived before concluding no reply will come;
    // low-priority trailing notices use WAKEUP_GRACE, and active mid-turn loops never trip WAKEUP_START_TIMEOUT.
    let no_unsettled = !parent_steps.get(watch.wake_from..).is_some_and(|tail| tail.iter().any(|s| !agy_step_settled(s)));
    let acp_quiet = watch.last_acp_activity.is_none_or(|t| t.elapsed() >= WAKEUP_GRACE);
    let grace_exceeded = if !no_unsettled {
        false
    } else if watch.cycle_start.is_none() {
        acp_quiet && done_at.elapsed() >= WAKEUP_GRACE
    } else if mid_turn {
        false
    } else if !has_planner_after_latest {
        let wait_since = watch.wakeup_seen_at.map_or(done_at, |seen| seen.max(done_at));
        let limit = if pending_wakeups_all_low { WAKEUP_GRACE } else { WAKEUP_START_TIMEOUT };
        acp_quiet && wait_since.elapsed() >= limit
    } else {
        false
    };

    if grace_exceeded || timed_out {
        watch.grace_expired = true;
        flush_ready_pending_calls(watch, true);
        if timed_out && (watch.wake || watch.reopened) {
            watch.wake_failed = true;
            return AgyStep::Done(None);
        }
        let need_resume = watch.wake || !watch.unresumed_items.is_empty();
        return AgyStep::Done(need_resume.then(|| agy_resume_req(watch, spec, next_id, pending)));
    }

    AgyStep::Wait
}

/// Read an Antigravity subagent's on-disk transcript (`brain/<task_id>/.system_generated/logs/transcript_full.jsonl`)
/// into structured events for `session.taskEvents`.
pub(crate) fn read_agy_subagent_log(task_id: &str, max_events: usize) -> Option<crate::history::SubagentDiskLog> {
    read_agy_subagent_log_in(&agy_brain_dir(), task_id, max_events)
}

pub(super) fn read_agy_subagent_log_in(
    brain_dir: &std::path::Path,
    task_id: &str,
    max_events: usize,
) -> Option<crate::history::SubagentDiskLog> {
    if !crate::adapters::is_valid_task_id(task_id) {
        return None;
    }
    let path = agy_transcript_path(brain_dir, task_id)?;
    let raw = std::fs::read(&path).ok()?;
    let (steps, _, _) = parse_agy_steps_from_bytes(&raw);
    let cap = max_events.clamp(1, 500);
    let mut buf = VecDeque::with_capacity(cap.min(256));
    let mut seq = 0i64;
    let mut truncated = false;
    let mut prompt: Option<String> = None;
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    let mut tool_uses = 0u64;
    let mut total_tokens = 0u64;
    let mut last_activity: Option<String> = None;
    let mut last_detail: Option<String> = None;
    let mut lane = AgyToolLane::default();
    let mut fallback_ts = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(now_ms);

    let push = |buf: &mut VecDeque<Event>, seq: &mut i64, ts: i64, body: EventBody, truncated: &mut bool| {
        *seq += 1;
        if buf.len() >= cap {
            buf.pop_front();
            *truncated = true;
        }
        buf.push_back(Event { seq: *seq, ts, body });
    };

    for (idx, step) in steps.iter().enumerate() {
        let ts = step["completed_at"]
            .as_str()
            .or_else(|| step["created_at"].as_str())
            .and_then(crate::util::parse_iso)
            .unwrap_or(fallback_ts);
        fallback_ts = ts;
        if started_at.is_none() {
            started_at = Some(ts);
        }
        ended_at = Some(ts);

        match step["type"].as_str().unwrap_or("") {
            "USER_INPUT" => {
                if let Some(text) = step["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if prompt.is_none() {
                        prompt = Some(crate::util::truncate(text, 16 * 1024));
                    } else {
                        push(
                            &mut buf,
                            &mut seq,
                            ts,
                            EventBody::UserMessage { text: text.to_string(), images: vec![], origin: None },
                            &mut truncated,
                        );
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(usage) = agy_step_usage(step) {
                    total_tokens = total_tokens
                        .saturating_add(usage.input_tokens)
                        .saturating_add(usage.cache_read_tokens)
                        .saturating_add(usage.output_tokens);
                }
                if let Some(th) = step["thinking"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    push(
                        &mut buf,
                        &mut seq,
                        ts,
                        EventBody::Thinking {
                            id: format!("agy-sub-t-{idx}"),
                            text: th.to_string(),
                        },
                        &mut truncated,
                    );
                }
                if let Some(tcs) = step["tool_calls"].as_array().filter(|a| !a.is_empty()) {
                    for (tc_idx, tc) in tcs.iter().enumerate() {
                        let tc_name = tc["name"].as_str().unwrap_or("tool");
                        let tc_args = tc["args"].clone();
                        let tc_id = tc["id"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("sub:{task_id}:{idx}:{tc_idx}"));
                        tool_uses += 1;
                        last_activity = Some(tc_name.to_string());
                        let detail = crate::adapters::summarize_input(tc_name, &tc_args);
                        last_detail = (!detail.is_empty()).then(|| crate::util::truncate(&detail, 200));
                        push(
                            &mut buf,
                            &mut seq,
                            ts,
                            EventBody::ToolCall {
                                id: tc_id.clone(),
                                name: tc_name.to_string(),
                                title: if detail.is_empty() { tc_name.to_string() } else { detail },
                                input: tc_args.clone(),
                                diffs: vec![],
                            },
                            &mut truncated,
                        );
                        lane.push_open(tc_id, tc_name.to_string(), tc_args);
                    }
                }
                if let Some(text) = step["content"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    push(
                        &mut buf,
                        &mut seq,
                        ts,
                        EventBody::AssistantText {
                            id: format!("agy-sub-a-{idx}"),
                            text: text.to_string(),
                        },
                        &mut truncated,
                    );
                }
            }
            "CHECKPOINT" => {
                if let Some(usage) = agy_step_usage(step) {
                    total_tokens = total_tokens
                        .saturating_add(usage.input_tokens)
                        .saturating_add(usage.cache_read_tokens)
                        .saturating_add(usage.output_tokens);
                }
            }
            "GENERIC" if agy_step_settled(step) => {
                let mut res = vec![];
                lane.generic(&mut res, step);
                for ev in res {
                    push(&mut buf, &mut seq, ts, ev, &mut truncated);
                }
            }
            "SYSTEM_MESSAGE" if agy_step_settled(step) => {
                let mut res = vec![];
                lane.system(&mut res, step);
                for ev in res {
                    push(&mut buf, &mut seq, ts, ev, &mut truncated);
                }
            }
            _ => {}
        }
    }

    let source = path.file_name().and_then(|n| n.to_str()).map(str::to_string);
    Some(crate::history::SubagentDiskLog {
        events: buf.into_iter().collect(),
        prompt,
        started_at,
        ended_at,
        tool_uses,
        total_tokens: (total_tokens > 0).then_some(total_tokens),
        activity: last_activity,
        activity_detail: last_detail,
        truncated,
        source,
    })
}

/// Google Antigravity (`agy acp`) ACP dialect with non-blocking dual timers and `spawn_blocking`
/// transcript refresh handle.
pub struct AntigravityDialect {
    pub(super) state: AgyState,
    tick: Option<tokio::time::Interval>,
    idle_tick: Option<tokio::time::Interval>,
    refresh: Option<tokio::task::JoinHandle<AgyRefreshBatch>>,
}

impl Default for AntigravityDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl AntigravityDialect {
    pub fn new() -> Self {
        Self {
            state: AgyState {
                enabled: true,
                ..Default::default()
            },
            tick: None,
            idle_tick: None,
            refresh: None,
        }
    }
}

impl super::dialect::AcpDialect for AntigravityDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn build_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![self.acp_arg().to_string()];
        // Allow-all: agy never sends its subagents' approval requests over ACP, so only this flag lets them run commands
        if spec.permission_mode == "bypass" {
            a.push("--dangerously-skip-permissions".into());
        }
        a.extend(spec.extra_args.iter().cloned());
        a
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "antigravity"
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
        self.state.enabled = true;
        self.state.effort = spec.effort.clone().filter(|e| !e.is_empty());
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}}
        })
    }

    fn can_start_prompt(&self, st: &State) -> bool {
        !st.pending.values().any(|p| matches!(p, Pending::PostWatchSync))
            && self.state.watch.as_ref().is_none_or(|watch| !watch.reopened)
    }

    fn can_enqueue_steer(&self, _st: &State) -> bool {
        self.state.compact.is_none()
    }

    fn is_holding_replay(&self) -> bool {
        self.state.replay.is_some()
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        next_effort(&mut self.state, st).into_iter().collect()
    }

    fn poll_background(
        &mut self,
        cx: &mut std::task::Context<'_>,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
    ) -> std::task::Poll<super::dialect::DialectBackgroundResult> {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::Poll;

        loop {
            if let Some(handle) = self.refresh.as_mut() {
                match Pin::new(handle).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(res) => {
                        self.refresh = None;
                        if let Ok(batch) = res {
                            if st.session_id.as_deref() == Some(batch.parent_sid.as_str()) {
                                let mut out = super::dialect::DialectBackgroundResult::default();
                                match batch.kind {
                                    AgyRefreshKind::Watch => {
                                        let (applied, req) = apply_agy_watch_batch(
                                            &mut self.state,
                                            st,
                                            spec,
                                            em,
                                            batch,
                                        );
                                        if applied {
                                            if let Some(m) = req {
                                                out.outbound.push(m);
                                            }
                                            out.drain_prompt = true;
                                        }
                                    }
                                    AgyRefreshKind::PromptBg => {
                                        if apply_agy_prompt_bg_batch(&mut self.state, st, em, batch) {
                                            out.drain_prompt = true;
                                        }
                                    }
                                    AgyRefreshKind::Idle => {
                                        if let Some(m) = apply_agy_idle_batch(
                                            &mut self.state,
                                            st,
                                            spec,
                                            em,
                                            batch,
                                        ) {
                                            out.outbound.push(m);
                                        }
                                    }
                                }
                                if !out.outbound.is_empty() || out.drain_prompt {
                                    return Poll::Ready(out);
                                }
                            }
                        }
                        continue;
                    }
                }
            }

            let active_watch = self.state.watch.is_some()
                || (self.state.enabled
                    && st.prompting
                    && (!self.state.open_bg_calls.is_empty()
                        || !self.state.bg_tasks.is_empty()
                        || !self.state.carry.bg_tasks.is_empty()
                        || !self.state.pending_calls.is_empty()
                        || !self.state.prompt_subs.is_empty()
                        || !self.state.carry.subs.is_empty()));
            if active_watch {
                let tick = self.tick.get_or_insert_with(|| {
                    let mut iv = tokio::time::interval(std::time::Duration::from_millis(250));
                    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    iv
                });
                if tick.poll_tick(cx).is_ready() {
                    if let Some(req) = snapshot_agy_refresh(&self.state, st, false) {
                        self.refresh = Some(tokio::task::spawn_blocking(move || run_agy_refresh(req)));
                        continue;
                    } else if self.state.watch.is_some() {
                        let mut out = super::dialect::DialectBackgroundResult {
                            outbound: vec![],
                            drain_prompt: true,
                        };
                        if let Some(m) = poll_agy_watch(&mut self.state, st, spec, em) {
                            out.outbound.push(m);
                        }
                        return Poll::Ready(out);
                    }
                    continue;
                }
            }

            let idle_watch = self.state.enabled
                && st.session_id.is_some()
                && !st.loading
                && !st.prompting
                && self.state.watch.is_none()
                && st.queue.is_empty();
            if idle_watch {
                let idle_tick = self.idle_tick.get_or_insert_with(|| {
                    let mut iv = tokio::time::interval(std::time::Duration::from_millis(500));
                    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    iv
                });
                if idle_tick.poll_tick(cx).is_ready() {
                    if let Some(req) = snapshot_agy_refresh(&self.state, st, true) {
                        self.refresh = Some(tokio::task::spawn_blocking(move || run_agy_refresh(req)));
                        continue;
                    }
                    continue;
                }
            }

            return Poll::Pending;
        }
    }

    fn supports_mid_turn_steer(&self, _st: &State, _prompt: &crate::adapters::Prompt) -> bool {
        true
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        em: &Emitter,
        sid: String,
        seq: u64,
        next: crate::adapters::Prompt,
    ) -> Option<Value> {
        // Concurrent `session/prompt`: Antigravity yields the earlier prompt and transfers live
        // turn ownership without cancelling running tools. Do NOT reset active turn / AgyWatch / background tracking.
        self.state
            .pending_flushed_replies
            .push_back(AgyPendingReplyEntry::Steer(next.text.trim().to_string()));
        let blocks = super::build_prompt_blocks(st, em, &next, false);
        let req = st.req(
            Pending::Prompt,
            "session/prompt",
            json!({"sessionId": sid, "prompt": blocks}),
        );
        st.concurrent_prompts.insert(st.next_id, (seq, next));
        Some(req)
    }

    fn on_prepare_prompt(
        &mut self,
        st: &mut State,
        em: &Emitter,
        p: &crate::adapters::Prompt,
        brain_dir_override: Option<&std::path::Path>,
    ) -> Option<Value> {
        self.state.prompt_gen = self.state.prompt_gen.wrapping_add(1);
        self.state.last_reply.clear();
        self.state.prompt_text = p.text.trim().to_string();
        self.state.pending_flushed_replies.clear();
        self.state.await_prompt_user_input = false;
        self.state.compact = None;
        self.state.pending_calls.clear();
        self.state.send_baselines.clear();
        self.state.prompt_subs.clear();
        self.state.prompt_sub_order.clear();
        self.state.prompt_discover_open.clear();
        self.state.open_bg_calls.clear();
        self.state.bg_tasks.clear();
        self.state.seen_system_steps.clear();
        // The watch can't run during a prompt (the parent's own steps would look like a wakeup): its running subagents
        // wait in carry for this prompt's watch. A report arriving meanwhile is handed to this turn by agy itself
        carry_agy_watch(&mut self.state, st, em);
        if self.state.enabled {
            st.tools.retain(|_, tool| !tool.detached_watch);
        }
        self.state.replay_hidden.clear();
        let unresumed = std::mem::take(&mut self.state.carry.unresumed_items);
        let default_dir = (self.state.enabled && brain_dir_override.is_none()).then(agy_brain_dir);
        let brain_dir = brain_dir_override.or(default_dir.as_deref());
        let pre_steps = match (st.session_id.as_deref(), brain_dir) {
            (Some(sid), Some(dir)) if self.state.enabled => {
                self.state.parent_transcript.refresh(dir, sid)
            }
            _ => std::sync::Arc::new(vec![]),
        };
        let pre_turn_steps = if self.state.enabled
            && (self.state.parent_transcript.seeded
                || (self.state.parent_transcript.stamp.is_none() && pre_steps.is_empty()))
        {
            // Transient read error on a baseline-seeded or unloaded transcript: keep known watermark instead of rewinding to 0.
            self.state.wake_from.max(pre_steps.len())
        } else {
            pre_steps.len()
        };
        self.state.pre_turn_steps = pre_turn_steps;
        self.state.flushed_reply_until = pre_turn_steps;
        self.state.prompt_discover_step = pre_turn_steps;
        self.state.wake_from = pre_turn_steps;
        if let Some(mut pf) = self.state.pending_flush.take() {
            self.state.await_prompt_user_input = true;
            if let Some(usage) = flush_agy_pending_usage(&mut pf, &pre_steps, pre_steps.len()) {
                em.event(EventBody::Usage { usage });
            }
        }
        self.state.replay = if self.state.enabled {
            let history = if self.state.last_streamed_steps < pre_steps.len() {
                extract_agy_history(&pre_steps[self.state.last_streamed_steps..])
            } else {
                vec![]
            };
            AgyReplayGuard::new(&p.text, unresumed, history)
        } else {
            None
        };
        if self.state.enabled && st.compact_manual && !pre_steps.is_empty() {
            let pre_tokens = agy_last_step_tokens(&pre_steps).or(self.state.context_tokens);
            self.state.compact = Some(AgyCompact {
                started: now_ms(),
                pre_tokens,
            });
            em.event(EventBody::Compact {
                phase: "start".into(),
                trigger: Some("manual".into()),
                pre_tokens: None,
                post_tokens: None,
                duration_ms: None,
            });
        }
        None
    }

    fn handle_set_model(&mut self, st: &mut State, model: String) -> Option<Value> {
        if let Some(opt) = self.state.models.iter().find(|m| m.id == model) {
            if self
                .state
                .effort
                .as_deref()
                .is_some_and(|e| !opt.efforts.iter().any(|l| l == e))
            {
                self.state.effort = None;
            }
        }
        if st.session_id.is_some() {
            super::request_model_with_dialect(st, self, model)
        } else {
            st.want_model = Some(model);
            None
        }
    }

    fn on_before_set_model(&mut self) {
        // Clear the previous model's thinking levels so next_effort waits for the new model's configOptions
        self.state.thought_levels.clear();
        self.state.thought_current = None;
    }

    fn on_set_effort(&mut self, st: &mut State, effort: String) -> Option<Value> {
        if effort.is_empty() {
            // Back to "default": clear the override and reset the current model once if it offers a default level
            self.state.effort = None;
            reset_effort_to_default(&mut self.state, st)
        } else {
            self.state.effort = Some(effort);
            next_effort(&mut self.state, st)
        }
    }

    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        antigravity_mode(perm)
    }

    fn open_session_request(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
        let mcp = self.filter_mcp_servers(st, spec, em);
        match &spec.resume {
            Some(sid) if self.state.enabled && !spec.replay && st.can_resume => {
                super::resume_session(st, spec, mcp, sid)
            }
            Some(sid) => super::load_session(st, spec, mcp, sid),
            None => super::new_session(st, spec, mcp),
        }
    }

    fn on_interrupt_prepare(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
    ) -> super::dialect::DialectInterruptEffect {
        let watch_reopened = self.state.watch.as_ref().is_some_and(|w| w.reopened);
        super::dialect::DialectInterruptEffect {
            outbound: vec![],
            had_active_state: watch_reopened,
            had_clearing_steer: false,
            emitted_turn_end: false,
        }
    }

    fn on_interrupt_finish(&mut self, st: &mut State, em: &Emitter) {
        // The watch's turn is only open while the parent's wakeup runs. Interrupting that stops the parent;
        // subagents still running stay background tasks (stopped one by one from the list)
        if self.state.watch.as_ref().is_some_and(|w| w.reopened) {
            carry_agy_watch(&mut self.state, st, em);
            if let Some(sid) = st.session_id.as_deref() {
                let dir = agy_brain_dir();
                self.state.parent_transcript.seed_stamp(&dir, sid);
                self.state.wake_from = self.state.wake_from.max(count_agy_transcript_steps(&dir, sid));
            }
            self.state.pending_flush = None;
            st.prompting = false;
            let keep_watch = !self.state.carry.is_empty() && st.session_id.is_some();
            if keep_watch {
                if let Some(sid) = st.session_id.clone() {
                    let steps = self.state.wake_from;
                    let mut w = AgyWatch::new(
                        sid,
                        agy_brain_dir(),
                        steps,
                        steps,
                        None,
                        HashMap::new(),
                        HashMap::new(),
                        st.perm != "bypass",
                    );
                    w.adopt(std::mem::take(&mut self.state.carry));
                    w.detached = true;
                    self.state.install_watch(w);
                }
            }
            em.watch_active(keep_watch);
            em.event(EventBody::TurnEnd {
                stop_reason: Some("cancelled".into()),
                model: None,
            });
        }
    }

    fn on_stop_task(&mut self, st: &mut State, em: &Emitter, task: &str) -> Option<Value> {
        // Background task ids are subagent conversation ids
        stop_agy_subagent(&mut self.state, st, em, task)
    }

    fn on_exit_cleanup(&mut self, _st: &mut State, em: &Emitter) {
        drop_agy_watch(&mut self.state, em);
    }

    fn login_command(&self) -> &'static str {
        "agy acp --login"
    }

    fn on_flush_segment(&mut self, _st: &mut State, seg: Seg, text: &mut String) -> bool {
        if !self.state.enabled {
            return true;
        }
        if let Some(guard) = self.state.replay.as_mut() {
            match guard.consume_text(seg, text) {
                AgyReplayAction::Drop => return false,
                AgyReplayAction::StripPrefix(rest) => {
                    self.state.replay = None;
                    *text = rest;
                }
                AgyReplayAction::Pass => {
                    self.state.replay = None;
                }
            }
        }
        true
    }

    fn on_agent_reply_flushed(&mut self, text: &str) {
        self.state.last_reply = text.to_string();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.state
                .pending_flushed_replies
                .push_back(AgyPendingReplyEntry::Text(trimmed.to_string()));
        }
    }

    fn on_user_chunk(&mut self, text: &str) {
        if self.state.enabled {
            if let Some(guard) = self.state.replay.as_mut() {
                if guard.on_user_chunk(text) {
                    self.state.replay = None;
                }
            }
        }
    }

    fn on_chunk_delta(&mut self, seg: Seg, id: &str, buf: &str, em: &Emitter) -> bool {
        if !self.state.enabled {
            return true;
        }
        if let Some(guard) = self.state.replay.as_mut() {
            guard.clear_user_buf();
            if guard.might_match_prefix(seg, buf) {
                return false;
            }
            // Diverged from pre-turn history: disarm guard and emit the buffered text as the first delta.
            self.state.replay = None;
            match seg {
                Seg::Agent => em.event(EventBody::assistant_delta(id.to_string(), buf.to_string())),
                Seg::Thought => em.event(EventBody::thinking_delta(id.to_string(), buf.to_string())),
                Seg::User => {}
            }
            return false;
        }
        true
    }

    fn on_set_effort_error(&mut self, _st: &mut State, em: &Emitter, msg: String) {
        self.state.effort = None;
        self.state.thought_current = None;
        em.event(EventBody::error_coded(
            ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
            format!("Failed to set thinking level: {msg}"),
        ));
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn on_session_result_ready(&mut self, st: &mut State, kind: Pending) {
        if !self.state.enabled {
            return;
        }
        if let Some(sid) = st.session_id.as_deref() {
            let dir = agy_brain_dir();
            self.state.parent_transcript.seed_stamp(&dir, sid);
            self.state.wake_from = count_agy_transcript_steps(&dir, sid);
        }
        self.state.pending_flush = None;
        if matches!(kind, Pending::Load | Pending::Resume) {
            // Guard the first prompt after resume against any pre-turn history agy may still replay.
            self.state.last_streamed_steps = 0;
        }
    }

    fn on_session_models(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
        _is_new: bool,
        out: &mut Vec<Value>,
    ) {
        let models = antigravity_models(r);
        read_thought_level(&mut self.state, r);
        // Antigravity's currentModelId is a model+level variant
        let current = super::config_params(r)
            .and_then(|(m, _)| m)
            .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        self.state.models = models.clone();
        self.state.model = current.clone();
        let active = want.as_deref().filter(|w| listed(w)).or(current.as_deref());
        if let Some(m) = active.and_then(|id| self.state.models.iter().find(|o| o.id == id)) {
            if self
                .state
                .effort
                .as_deref()
                .is_some_and(|e| !m.efforts.iter().any(|l| l == e))
            {
                self.state.effort = None;
            }
        }
        let wanted = want.filter(|w| listed(w));
        em.models(models);
        st.model_current = current.clone();
        match (wanted, &current) {
            (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                out.push(super::set_model_with_dialect(st, self, &w))
            }
            (_, Some(c)) => em.model(c),
            _ => {}
        }
    }

    fn on_concurrent_prompt_done(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        if let Some(usage) = super::prompt_usage(&r["usage"]) {
            em.event(EventBody::Usage { usage });
        }
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        self.state.replay = None;
        self.state.replay_hidden.clear();
        self.state.pending_flushed_replies.clear();
        self.state.await_prompt_user_input = false;
        self.state.prompt_subs.clear();
        self.state.prompt_sub_order.clear();
        self.state.prompt_discover_open.clear();
        mark_agy_prompt_error(&mut self.state, st, &agy_brain_dir());
        if let Some(m) = self.state.compact.take() {
            st.compact_manual = false;
            let duration_ms = u64::try_from((now_ms() - m.started).max(0)).ok();
            em.event(EventBody::Compact {
                phase: "failed".into(),
                trigger: Some("manual".into()),
                pre_tokens: m.pre_tokens,
                post_tokens: None,
                duration_ms,
            });
        }
    }

    fn on_prompt_before_flush(&mut self, st: &mut State, em: &Emitter) {
        if self.state.enabled {
            settle_agy_prompt_bg(&mut self.state, st, em);
        }
    }

    fn check_turn_limit_ms(&self, _st: &State) -> Option<i64> {
        antigravity_limit(&self.state.last_reply)
    }

    fn on_prompt_done_usage(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter, r: &Value) {
        let steps_ref = if self.state.enabled {
            self.state.replay = None;
            self.state.replay_hidden.clear();
            if st.steer_unsupported {
                self.state
                    .pending_flushed_replies
                    .retain(|entry| !matches!(entry, AgyPendingReplyEntry::Steer(_)));
            }
            let steps = self.state.parent_transcript.steps.clone();
            settle_agy_compactions(&mut self.state, st, spec, em, &steps);
            record_agy_prompt_end(&mut self.state, &steps);
            Some(steps)
        } else {
            None
        };
        if let Some(usage) = super::prompt_usage(&r["usage"]) {
            em.event(EventBody::Usage { usage });
        } else if r["usage"].is_null() {
            if let Some(steps) = steps_ref.as_deref() {
                let end = self.state.wake_from.min(steps.len());
                let mut emitted = HashSet::new();
                if self.state.pre_turn_steps < end {
                    let mut sum = Usage::default();
                    let mut any = false;
                    for (idx, step) in steps
                        .iter()
                        .enumerate()
                        .take(end)
                        .skip(self.state.pre_turn_steps)
                    {
                        if let Some(u) = agy_step_usage(step) {
                            emitted.insert(idx);
                            sum.add(&u);
                            any = true;
                        }
                    }
                    if any {
                        em.event(EventBody::Usage { usage: sum });
                    }
                }
                if let Some(pf) = self.state.pending_flush.as_mut() {
                    pf.needs_usage = true;
                    pf.emitted_usage_steps = emitted;
                }
            }
        }
    }

    fn on_prompt_done_post(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        stop_reason: &Option<String>,
        meta_err: bool,
        limit_hit: bool,
        aborted: bool,
        out: &mut Vec<Value>,
    ) -> bool {
        if !self.state.enabled {
            return false;
        }
        let steps = self.state.parent_transcript.steps.clone();
        let should_watch = agy_needs_watch_after_prompt(
            &mut self.state,
            &steps,
            meta_err,
            limit_hit,
            stop_reason.as_deref() == Some("cancelled"),
        );
        if should_watch {
            if let Some(sid) = st.session_id.clone() {
                let mut watch = AgyWatch::new(
                    sid,
                    agy_brain_dir(),
                    self.state.pre_turn_steps,
                    self.state.wake_from,
                    stop_reason.clone(),
                    std::mem::take(&mut self.state.pending_calls),
                    std::mem::take(&mut self.state.send_baselines),
                    st.perm != "bypass",
                )
                .with_open_bg_calls(std::mem::take(&mut self.state.open_bg_calls))
                .with_pending_flush(self.state.pending_flush.take())
                .with_parent_transcript(self.state.parent_transcript.clone());
                watch.adopt_prompt_subs(
                    std::mem::take(&mut self.state.prompt_sub_order),
                    std::mem::take(&mut self.state.prompt_subs),
                    self.state.prompt_discover_step,
                    std::mem::take(&mut self.state.prompt_discover_open),
                );
                watch.adopt(std::mem::take(&mut self.state.carry));
                watch.adopt_bg(
                    std::mem::take(&mut self.state.bg_tasks),
                    std::mem::take(&mut self.state.seen_system_steps),
                );
                // The turn ends now; subagents and background tasks go on in the background
                watch.detached = true;
                // One pass right away, so tasks that already finished are picked up without waiting for a tick
                let step = step_agy_watch(&mut watch, spec, em, &mut st.next_id, &mut st.pending);
                mark_watch_settled(&mut self.state, st, Some(spec), em, &mut watch);
                st.prompting = false;
                // A wakeup already seen in this pass reopened the turn: that one ends it.
                // If fallback prompts are queued in `st.queue`, hold TurnEnd so `drain_queued_prompt`
                // continues the turn without triggering premature Idle or `restart_pending` teardown.
                let reopened = watch.reopened;
                let has_queued = !aborted && !st.queue.is_empty();
                if !reopened && !has_queued {
                    em.event(EventBody::TurnEnd {
                        stop_reason: watch.stop_reason.clone(),
                        model: None,
                    });
                }
                match step {
                    AgyStep::Done(req) => {
                        remember_agy_wake_progress(&mut self.state, &watch);
                        self.state.preserve_parent_from(&mut watch);
                        self.state
                            .carry
                            .unresumed_items
                            .append(&mut watch.unresumed_items);
                        out.extend(req);
                        if reopened && !has_queued {
                            em.event(agy_wake_end(&watch));
                        }
                    }
                    AgyStep::CycleEnd => {
                        remember_agy_wake_progress(&mut self.state, &watch);
                        if reopened {
                            watch.reopened = false;
                            if !has_queued {
                                em.event(agy_wake_end(&watch));
                            }
                        }
                        watch.wake = false;
                        watch.wake_failed = false;
                        self.state.install_watch(watch);
                    }
                    AgyStep::Wait => {
                        self.state.install_watch(watch);
                    }
                }
                return true;
            }
        }
        for (_, mut t) in self.state.prompt_subs.drain() {
            let mut close_out = vec![];
            t.lane.close_all(&mut close_out);
            for body in close_out {
                em.event(body);
            }
        }
        self.state.prompt_sub_order.clear();
        self.state.prompt_discover_open.clear();
        for (id, _) in self.state.pending_calls.drain() {
            em.event(EventBody::ToolResult {
                id,
                output: String::new(),
                is_error: false,
            });
        }
        for mut t in self.state.bg_tasks.drain(..) {
            if !t.done {
                if let Some(id) = t.tc_id.take() {
                    if let Some(tool) = st.tools.get_mut(&id) {
                        tool.done = true;
                    }
                    em.event(EventBody::ToolResult {
                        id,
                        output: String::new(),
                        is_error: false,
                    });
                }
            }
        }
        self.state.open_bg_calls.clear();
        self.state.seen_system_steps.clear();
        em.background_tasks(current_agy_tasks(&self.state));
        false
    }

    fn on_model_switch_pre_replace(&mut self, _st: &mut State, _em: &Emitter, model: &str, r: &Value) {
        if !self.state.enabled {
            return;
        }
        self.state.model = Some(model.to_string());
        read_thought_level(&mut self.state, r);
        if self
            .state
            .effort
            .as_deref()
            .is_some_and(|e| !agy_model_supports_effort(&self.state, e))
        {
            self.state.effort = None;
        }
    }

    fn on_set_effort_result(&mut self, _st: &mut State, _em: &Emitter, r: &Value) {
        read_thought_level(&mut self.state, r);
    }

    fn on_post_watch_sync_result(&mut self) {
        self.state.carry.unresumed_items.clear();
        self.state.last_streamed_steps = self.state.last_streamed_steps.max(self.state.wake_from);
    }

    fn on_permission_queued(&mut self, st: &mut State, em: &Emitter, params: &Value) {
        agy_detached_permission(&mut self.state, st, params);
        if self.state.watch.is_some() {
            em.watch_active(true);
        }
    }

    fn on_session_update_pre(&mut self, st: &mut State, em: &Emitter, params: &Value) -> bool {
        if agy_detached_update(&mut self.state, st, params, agy_brain_dir) {
            if self.state.watch.is_some() {
                em.watch_active(true);
            }
            return true;
        }
        false
    }

    fn on_config_option_update(&mut self, _st: &mut State, _em: &Emitter, u: &Value) {
        read_thought_level(&mut self.state, u);
    }

    fn on_usage_update(&mut self, _st: &State, _u: &Value, used: Option<f64>) {
        if self.state.enabled {
            if let Some(u) = used {
                self.state.context_tokens = Some(u.round() as u64);
            }
        }
    }

    fn is_tool_call_hidden(&self, id: &str) -> bool {
        self.state.replay_hidden.contains(id)
    }

    fn on_tool_call_filter(
        &mut self,
        st: &State,
        known: bool,
        id: &str,
        u: &Value,
        t: &ToolState,
    ) -> bool {
        if !known && self.state.enabled && !st.loading && u["sessionUpdate"] == "tool_call" {
            if let Some(guard) = self.state.replay.as_mut() {
                let agy_name = if t.name == "other" || t.name.is_empty() {
                    t.title.as_str()
                } else {
                    t.name.as_str()
                };
                if guard.consume_tool(agy_name, &t.input) {
                    if !id.is_empty() {
                        self.state.replay_hidden.insert(id.to_string());
                    }
                    return false;
                }
                // An unmatched new tool call means the live turn has started.
                self.state.replay = None;
            }
        }
        true
    }

    fn format_command_text(&self, raw: &str) -> Option<String> {
        antigravity_command_text(raw)
    }

    fn on_tool_call_emitted(&mut self, st: &State, id: &str, t: &ToolState) {
        if !self.state.enabled || st.loading {
            return;
        }
        let agy_tool = if t.name == "other" || t.name.is_empty() {
            t.title.as_str()
        } else {
            t.name.as_str()
        };
        if is_agy_subagent_tool(agy_tool, &t.input) {
            let target = agy_recipient(&t.input).map(str::to_string);
            if agy_tool.eq_ignore_ascii_case("send_message") {
                if let Some(recip) = target.as_deref() {
                    self.state
                        .send_baselines
                        .entry(recip.to_string())
                        .or_insert_with(|| count_agy_transcript_steps(&agy_brain_dir(), recip));
                }
            }
            let seq = self.state.next_call_seq();
            self.state.pending_calls.insert(
                id.to_string(),
                AgyPendingCall {
                    seq,
                    name: agy_tool.to_string(),
                    target_subagent: target,
                    desc: agy_task_desc(&t.input),
                    input: t.input.clone(),
                },
            );
        } else if !t.done
            && is_agy_bg_tool(agy_tool)
            && !self.state.open_bg_calls.iter().any(|(x, _)| x == id)
        {
            self.state
                .open_bg_calls
                .push_back((id.to_string(), agy_tool.to_string()));
        }
    }

    fn on_tool_call_done(
        &mut self,
        st: &mut State,
        em: &Emitter,
        id: &str,
        status: &str,
        command_text: bool,
        _u: &Value,
        t: &ToolState,
        output: &mut String,
        _is_error: &mut bool,
    ) -> bool {
        // `agy acp` reports invoke_subagent / send_message completed immediately after spawning, with empty output,
        // and background run_command / schedule / run_workflow with a "Tool is running as a background task" notice.
        // Hold the ToolResult until the background work finishes and produces its real result.
        let agy_tool = if t.name == "other" || t.name.is_empty() {
            t.title.as_str()
        } else {
            t.name.as_str()
        };
        if self.state.enabled
            && !st.loading
            && is_agy_manage_task_tool(agy_tool)
            && arg_str(&t.input["Action"])
                .or_else(|| arg_str(&t.input["action"]))
                .is_some_and(|a| a.eq_ignore_ascii_case("kill"))
            && (!self.state.bg_tasks.is_empty()
                || !self.state.carry.bg_tasks.is_empty()
                || !self.state.open_bg_calls.is_empty())
        {
            let step_status = if status == "failed" { "ERROR" } else { "DONE" };
            let notice =
                parse_agy_manage_task_terminal_text(step_status, Some((agy_tool, &t.input)), output);
            match notice {
                Some(ref n @ AgyTaskNotice::Canceled { .. }) => {
                    let settled = settle_agy_bg_with_acp_notice(&mut self.state, st, em, n);
                    if !settled && !self.state.open_bg_calls.is_empty() {
                        poll_agy_prompt_bg(&mut self.state, st, em);
                        let _ = settle_agy_bg_with_acp_notice(&mut self.state, st, em, n);
                    }
                }
                Some(ref n @ AgyTaskNotice::Finished { .. }) => {
                    // Poll transcript first so any real SYSTEM_MESSAGE (stdout / non-zero exit code)
                    // takes precedence over "is not running", and any open_bg_calls are discovered first.
                    poll_agy_prompt_bg(&mut self.state, st, em);
                    if self.state.parent_transcript.path.is_none() {
                        let _ = settle_agy_bg_with_acp_notice(&mut self.state, st, em, n);
                    }
                }
                _ => {
                    poll_agy_prompt_bg(&mut self.state, st, em);
                }
            }
        }
        let bg_parsed = (self.state.enabled
            && !st.loading
            && status == "completed"
            && !command_text
            && is_agy_bg_tool(agy_tool))
        .then(|| parse_agy_bg_task(output))
        .flatten();
        let mut already_settled = false;
        if self.state.enabled
            && !st.loading
            && bg_parsed.is_none()
            && !command_text
            && (output.is_empty() || output == "{}")
            && is_agy_bg_tool(agy_tool)
            && (!self.state.open_bg_calls.is_empty()
                || self
                    .state
                    .bg_tasks
                    .iter()
                    .chain(&self.state.carry.bg_tasks)
                    .any(|b| !b.done && b.tc_id.as_deref() == Some(id)))
        {
            poll_agy_prompt_bg(&mut self.state, st, em);
            already_settled = st.tools.get(id).is_some_and(|existing| existing.done);
        }
        self.state.open_bg_calls.retain(|(x, _)| x != id);
        let mut defer_agy = already_settled
            || (self.state.enabled
                && !st.loading
                && status == "completed"
                && output.is_empty()
                && self.state.pending_calls.contains_key(id));
        if let Some(parsed) = bg_parsed {
            let (kind, is_daemon, timer_cond, meta_desc) =
                agy_bg_meta(agy_tool, &t.input, &parsed.description);
            if !is_daemon {
                defer_agy = true;
                if let Some(existing) = self.state.bg_tasks.iter_mut().find(|b| b.id == parsed.id) {
                    if !existing.done {
                        existing.tc_id.get_or_insert_with(|| id.to_string());
                    }
                } else {
                    let desc = if !meta_desc.is_empty() {
                        meta_desc
                    } else {
                        parsed.id.clone()
                    };
                    self.state.bg_tasks.push(AgyBgTask {
                        id: parsed.id,
                        kind,
                        description: desc,
                        started_at: now_ms(),
                        output_file: parsed.output_file,
                        tc_id: Some(id.to_string()),
                        is_daemon: false,
                        timer_cond,
                        done: false,
                        stopped: false,
                        announced: false,
                        result: None,
                        reported_at_step: None,
                    });
                    em.background_tasks(current_agy_tasks(&self.state));
                }
            }
        } else if self.state.enabled
            && !st.loading
            && (status == "failed" || status == "completed")
            && (output.is_empty() || output == "{}")
            && self
                .state
                .bg_tasks
                .iter()
                .chain(&self.state.carry.bg_tasks)
                .chain(self.state.watch.as_ref().into_iter().flat_map(|w| w.bg_tasks.iter()))
                .any(|b| !b.done && b.tc_id.as_deref() == Some(id))
        {
            defer_agy = true;
        }
        if !defer_agy {
            self.state.pending_calls.remove(id);
            for b in self
                .state
                .bg_tasks
                .iter_mut()
                .chain(self.state.carry.bg_tasks.iter_mut())
            {
                if b.tc_id.as_deref() == Some(id) {
                    b.tc_id = None;
                }
            }
        }
        defer_agy
    }
}

