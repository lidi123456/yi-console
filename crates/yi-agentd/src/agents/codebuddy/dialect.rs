//! CodeBuddy ACP protocol dialect (`codebuddy --acp`).

use crate::adapters::acp::{
    build_prompt_blocks, diff_session_usage, AcpDialect, Pending, State,
};
use crate::adapters::{Prompt, StartSpec};
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::{EventBody, Usage};

#[derive(Default)]
pub(crate) struct CodebuddyState {
    pub(crate) projects_dir: Option<PathBuf>,
    pub(crate) seen_usage: HashMap<String, Usage>,
    pub(crate) usage_seeded: bool,
    pub(crate) turn_credits: f64,
    /// ACP credits emitted early while waiting for CodeBuddy's JSONL log to flush matching records.
    pub(crate) acp_credited_advance: f64,
}

fn find_codebuddy_session_file(projects_dir: Option<&Path>, sid: &str) -> Option<PathBuf> {
    if let Some(dir) = projects_dir {
        if let Some(p) = crate::history::find_jsonl_by_stem(dir, sid) {
            return Some(p);
        }
    }
    super::history::find_codebuddy_file(sid)
}

pub(crate) fn seed_codebuddy_usage(cb: &mut CodebuddyState, st: &State) {
    cb.usage_seeded = true;
    cb.turn_credits = 0.0;
    cb.acp_credited_advance = 0.0;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_codebuddy_session_file(cb.projects_dir.as_deref(), sid) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    cb.seen_usage = super::stats::session_usage(&text);
}

pub(crate) fn sync_codebuddy_usage(cb: &mut CodebuddyState, st: &State, em: &Emitter) {
    let acp_credits = std::mem::take(&mut cb.turn_credits);
    let path = st
        .session_id
        .as_deref()
        .and_then(|sid| find_codebuddy_session_file(cb.projects_dir.as_deref(), sid));
    let mut jsonl_delta = None;
    if let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) {
        let latest = super::stats::session_usage(&text);
        if !cb.usage_seeded {
            cb.usage_seeded = true;
            if st.resumed {
                cb.seen_usage = latest;
            } else {
                jsonl_delta = diff_session_usage(&mut cb.seen_usage, latest);
            }
        } else {
            jsonl_delta = diff_session_usage(&mut cb.seen_usage, latest);
        }
    } else {
        cb.usage_seeded = true;
    }

    let mut out = jsonl_delta.unwrap_or_default();
    let jsonl_credits = out.credits;
    let offset = jsonl_credits.min(cb.acp_credited_advance);
    cb.acp_credited_advance -= offset;
    let net_jsonl = jsonl_credits - offset;
    if net_jsonl >= acp_credits {
        out.credits = net_jsonl;
    } else {
        out.credits = acp_credits;
        cb.acp_credited_advance += acp_credits - net_jsonl;
    }
    if out.input_tokens + out.output_tokens + out.cache_read_tokens + out.cache_write_tokens > 0
        || out.credits > 1e-9
    {
        em.event(EventBody::Usage { usage: out });
    }
}

/// CodeBuddy command results are a "Command / Stdout / Stderr / Exit Code / Signal" text block; keep only the output,
/// and add an "exit code: N" line when the exit code isn't 0 (the frontend marks it failed based on that).
pub(crate) fn codebuddy_bash_text(t: &str) -> Option<String> {
    if !t.starts_with("Command:") {
        return None;
    }
    let field = |name: &str, next: &[&str]| -> Option<String> {
        let i = t.find(&format!("\n{name}:"))? + name.len() + 2;
        let rest = &t[i..];
        let end = next
            .iter()
            .filter_map(|n| rest.find(&format!("\n{n}:")))
            .min()
            .unwrap_or(rest.len());
        let v = rest[..end].trim();
        (!v.is_empty() && v != "(empty)" && v != "(none)").then(|| v.to_string())
    };
    let tail = [
        "Stderr",
        "Exit Code",
        "Signal",
        "Error",
        "Background PIDs",
        "Process Group PGID",
    ];
    let mut parts: Vec<String> = [field("Stdout", &tail), field("Stderr", &tail[1..])]
        .into_iter()
        .flatten()
        .collect();
    if let Some(c) = field("Exit Code", &tail[2..]).filter(|c| c != "0") {
        parts.push(format!("exit code: {c}"));
    }
    Some(parts.join("\n"))
}

/// CodeBuddy ACP dialect (`codebuddy --acp`).
#[derive(Default)]
pub struct CodebuddyDialect {
    pub(crate) state: CodebuddyState,
}

impl CodebuddyDialect {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AcpDialect for CodebuddyDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn acp_arg(&self) -> &'static str {
        "--acp"
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "codebuddy"
    }

    fn login_command(&self) -> &'static str {
        "codebuddy (then run /login)"
    }

    fn supports_mid_turn_steer(&self, _st: &State, _prompt: &Prompt) -> bool {
        true
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        em: &Emitter,
        sid: String,
        seq: u64,
        next: Prompt,
    ) -> Option<Value> {
        let blocks = build_prompt_blocks(st, em, &next, false);
        let req = st.req(
            Pending::Steer,
            "session/steer",
            json!({"sessionId": sid, "contentBlocks": blocks}),
        );
        st.steers.insert(st.next_id, (seq, next));
        Some(req)
    }

    fn on_session_ready_usage(&mut self, st: &mut State, _em: &Emitter, is_new: bool) {
        if is_new {
            self.state.usage_seeded = true;
            self.state.turn_credits = 0.0;
            self.state.acp_credited_advance = 0.0;
        } else {
            seed_codebuddy_usage(&mut self.state, st);
        }
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        sync_codebuddy_usage(&mut self.state, st, em);
    }

    fn on_prompt_done_usage(
        &mut self,
        st: &mut State,
        _spec: &StartSpec,
        em: &Emitter,
        _r: &Value,
    ) {
        sync_codebuddy_usage(&mut self.state, st, em);
    }

    fn on_usage_update(&mut self, st: &State, u: &Value, _used: Option<f64>) {
        if st.loading {
            return;
        }
        let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
        let is_credits = currency.is_empty()
            || currency.eq_ignore_ascii_case("credit")
            || currency.eq_ignore_ascii_case("credits");
        if is_credits {
            if let Some(c) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) {
                self.state.turn_credits += c;
            }
        }
    }

    fn format_raw_output_text(&self, raw: &str) -> String {
        codebuddy_bash_text(raw).unwrap_or_else(|| raw.to_string())
    }
}
