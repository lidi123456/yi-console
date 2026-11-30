use super::{flush, State};
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use yi_proto::*;

/// Per-process Qoder state isolated from other ACP providers.
#[derive(Default)]
pub(super) struct QoderState {
    pub(super) config_dir: Option<PathBuf>,
    /// Qoder: a background-task wakeup still streaming after the prompt returned; see `qoder_wake_touch` / `qoder_wake_settle`
    pub(super) wake: Option<QoderWake>,
    /// Subagent (Agent / Task) tool calls still running in the foreground. Qoder's ACP bridge forwards every subagent's
    /// streamed text, thinking and tool calls as the parent session's own updates, with nothing to tell them apart, so
    /// parallel subagents came out as one reply cut mid-word by "thinking" blocks. The parent is blocked on these calls,
    /// so while any runs, chunks and new tool calls belong to subagents: they are dropped like Claude's subagent
    /// messages (`parent_tool_use_id`), and the subagent's report arrives as the Agent call's result
    pub(super) subagents: HashSet<String>,
    /// Tool calls started by subagents, hidden along with their updates
    pub(super) hidden: HashSet<String>,
    pub(super) seen_usage: HashMap<String, Usage>,
    pub(super) usage_seeded: bool,
}

/// A Qoder wakeup that ends on a reply with nothing left open settles after this much silence
pub(super) const QODER_WAKE_REPLY_QUIET_MS: i64 = 5_000;
/// Fallback silence before closing a Qoder wakeup that stopped mid-work (long model latency between steps)
pub(super) const QODER_WAKE_QUIET_MS: i64 = 45_000;
/// A wakeup tool call that never reports a terminal status blocks settling only this long (finite fallback)
pub(super) const QODER_WAKE_OPEN_TOOL_CAP_MS: i64 = 120_000;

/// Qoder's ACP bridge can return `end_turn` while a background task is still running, then keep streaming the
/// task's wakeup as fresh updates with no second stopReason. Tracks that reopened stream so it can be closed.
pub(super) struct QoderWake {
    /// Wall-clock ms of the last content update
    pub(super) last: i64,
    /// The last content update was assistant text: a trailing reply with nothing open means the wakeup is done
    pub(super) trailing_text: bool,
    /// Tool calls already open (or stuck) when the wakeup began: they belong to earlier turns and must not block settling
    pub(super) pre_open: HashSet<String>,
}

/// Reopen the turn on the first wakeup content update so the UI shows it running and the process isn't reaped
/// as idle; `qoder_wake_settle` closes it once the stream goes quiet. Only Qoder (the config dir marks it).
pub(super) fn qoder_wake_touch(st: &mut State, em: &Emitter, u: &Value) {
    if st.qoder.config_dir.is_none() || st.prompting || st.loading || st.session_id.is_none() {
        return;
    }
    let kind = u["sessionUpdate"].as_str().unwrap_or("");
    let trailing_text = match kind {
        "agent_message_chunk" => true,
        "agent_thought_chunk" | "tool_call" => false,
        "tool_call_update" => {
            // A late terminal update of an already-known tool is not new work: after an interrupt (or between
            // wakeups) it must not reopen the session; while a wakeup is open it only refreshes the quiet timer
            let terminal = matches!(u["status"].as_str(), Some("completed" | "failed"));
            let known = st.tools.contains_key(u["toolCallId"].as_str().unwrap_or(""));
            if terminal && known && st.qoder.wake.is_none() {
                return;
            }
            false
        }
        _ => return,
    };
    if st.qoder.wake.is_none() {
        em.status(SessionStatus::Running, None);
        em.watch_active(true);
        let pre_open = st.tools.iter().filter(|(_, t)| !t.done).map(|(id, _)| id.clone()).collect();
        st.qoder.wake = Some(QoderWake { last: now_ms(), trailing_text, pre_open });
    } else if let Some(w) = st.qoder.wake.as_mut() {
        w.last = now_ms();
        w.trailing_text = trailing_text;
    }
}

/// Close a reopened Qoder wakeup once its stream is quiet and nothing is still open (tool calls opened by this
/// wakeup, approvals, or a real prompt that now owns the turn). A trailing reply settles quickly; mid-work silence
/// waits out the fallback. The last buffered segment is flushed first so the reply isn't lost to the TurnEnd.
pub(super) fn qoder_wake_settle(st: &mut State, em: &Emitter) {
    let Some(w) = st.qoder.wake.as_ref() else { return };
    let (last, trailing_text) = (w.last, w.trailing_text);
    let pre_open = &w.pre_open;
    if st.prompting || !st.queue.is_empty() {
        return;
    }
    if !st.perms.is_empty() || !st.cursor.asks.is_empty() || !st.elicits.is_empty() {
        return;
    }
    let open = st.tools.iter().any(|(id, t)| !t.done && !pre_open.contains(id));
    let elapsed = now_ms() - last;
    if open && elapsed < QODER_WAKE_OPEN_TOOL_CAP_MS {
        return;
    }
    let quiet = if trailing_text { QODER_WAKE_REPLY_QUIET_MS } else { QODER_WAKE_QUIET_MS };
    if elapsed < quiet {
        return;
    }
    // Persist the last buffered reply before the TurnEnd clears the live buffer, then commit atomically:
    // if a real user turn opened meanwhile it owns the session, so leave the wake for its prompt to take over
    flush(st, em);
    sync_qoder_usage(st, em);
    if !em.end_wake_turn() {
        return;
    }
    st.qoder.wake = None;
    st.end_subagents();
    em.watch_active(false);
}


/// Qoder's ACP doesn't push usage_update; take the context ratio from the last record with context_usage_ratio in the session jsonl
pub(super) fn qoder_context(sid: &str) -> Option<f64> {
    let path = crate::history::find_qoder_file(sid)?;
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines().rev() {
        if !line.contains("\"context_usage_ratio\"") {
            continue;
        }
        let v: Value = serde_json::from_str(line).ok()?;
        if let Some(r) = v["message"]["usage"]["context_usage_ratio"].as_f64().filter(|r| *r > 0.0) {
            return Some(r * 100.0);
        }
    }
    None
}

pub(super) fn diff_session_usage(
    seen: &mut HashMap<String, Usage>,
    latest: HashMap<String, Usage>,
) -> Option<Usage> {
    let mut delta = Usage::default();
    let mut any = false;
    for (k, u) in latest {
        let prev = seen.get(&k).cloned().unwrap_or_default();
        let di = u.input_tokens.saturating_sub(prev.input_tokens);
        let do_ = u.output_tokens.saturating_sub(prev.output_tokens);
        let dcr = u.cache_read_tokens.saturating_sub(prev.cache_read_tokens);
        let dcw = u.cache_write_tokens.saturating_sub(prev.cache_write_tokens);
        let dc = if u.credits > prev.credits {
            u.credits - prev.credits
        } else {
            0.0
        };
        if di > 0 || do_ > 0 || dcr > 0 || dcw > 0 || dc > 0.0 {
            delta.input_tokens += di;
            delta.output_tokens += do_;
            delta.cache_read_tokens += dcr;
            delta.cache_write_tokens += dcw;
            delta.credits += dc;
            any = true;
        }
        seen.insert(k, u);
    }
    any.then_some(delta)
}

fn find_qoder_session_file(config_dir: Option<&Path>, sid: &str) -> Option<PathBuf> {
    if let Some(dir) = config_dir {
        if let Some(p) = crate::history::find_jsonl_by_stem(&dir.join("projects"), sid) {
            return Some(p);
        }
    }
    crate::history::find_qoder_file(sid)
}

pub(super) fn seed_qoder_usage(st: &mut State) {
    st.qoder.usage_seeded = true;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_qoder_session_file(st.qoder.config_dir.as_deref(), sid) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    st.qoder.seen_usage = crate::stats::qoder_session_usage(&text);
}

pub(super) fn sync_qoder_usage(st: &mut State, em: &Emitter) {
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_qoder_session_file(st.qoder.config_dir.as_deref(), sid) else {
        st.qoder.usage_seeded = true;
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let latest = crate::stats::qoder_session_usage(&text);
    if !st.qoder.usage_seeded {
        st.qoder.usage_seeded = true;
        if st.resumed {
            st.qoder.seen_usage = latest;
            return;
        }
    }
    if let Some(usage) = diff_session_usage(&mut st.qoder.seen_usage, latest) {
        em.event(EventBody::Usage { usage });
    }
}

fn find_codebuddy_session_file(projects_dir: Option<&Path>, sid: &str) -> Option<PathBuf> {
    if let Some(dir) = projects_dir {
        if let Some(p) = crate::history::find_jsonl_by_stem(dir, sid) {
            return Some(p);
        }
    }
    crate::history::find_codebuddy_file(sid)
}

pub(super) fn seed_codebuddy_usage(st: &mut State) {
    st.codebuddy.usage_seeded = true;
    st.codebuddy.turn_credits = 0.0;
    st.codebuddy.acp_credited_advance = 0.0;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_codebuddy_session_file(st.codebuddy.projects_dir.as_deref(), sid) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    st.codebuddy.seen_usage = crate::stats::codebuddy_session_usage(&text);
}

pub(super) fn sync_codebuddy_usage(st: &mut State, em: &Emitter) {
    let acp_credits = std::mem::take(&mut st.codebuddy.turn_credits);
    let path = st
        .session_id
        .as_deref()
        .and_then(|sid| find_codebuddy_session_file(st.codebuddy.projects_dir.as_deref(), sid));
    let mut jsonl_delta = None;
    if let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) {
        let latest = crate::stats::codebuddy_session_usage(&text);
        if !st.codebuddy.usage_seeded {
            st.codebuddy.usage_seeded = true;
            if st.resumed {
                st.codebuddy.seen_usage = latest;
            } else {
                jsonl_delta = diff_session_usage(&mut st.codebuddy.seen_usage, latest);
            }
        } else {
            jsonl_delta = diff_session_usage(&mut st.codebuddy.seen_usage, latest);
        }
    } else {
        st.codebuddy.usage_seeded = true;
    }

    let mut out = jsonl_delta.unwrap_or_default();
    let jsonl_credits = out.credits;
    let offset = jsonl_credits.min(st.codebuddy.acp_credited_advance);
    st.codebuddy.acp_credited_advance -= offset;
    let net_jsonl = jsonl_credits - offset;
    if net_jsonl >= acp_credits {
        out.credits = net_jsonl;
    } else {
        out.credits = acp_credits;
        st.codebuddy.acp_credited_advance += acp_credits - net_jsonl;
    }
    if out.input_tokens + out.output_tokens + out.cache_read_tokens + out.cache_write_tokens > 0
        || out.credits > 1e-9
    {
        em.event(EventBody::Usage { usage: out });
    }
}

