//! GitHub Copilot CLI ACP protocol dialect (`copilot --acp --stdio`).

use crate::adapters::acp::dialect::DialectInterruptEffect;
use crate::adapters::acp::{
    config_model_option, diff_session_usage, AcpDialect, Pending, State,
};
use crate::adapters::{Prompt, StartSpec};
use crate::agents::common::acp_effort::AcpEffortTracker;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use yi_proto::{EventBody, Usage};

const MODE_AGENT: &str = "https://agentclientprotocol.com/protocol/session-modes#agent";
const MODE_PLAN: &str = "https://agentclientprotocol.com/protocol/session-modes#plan";

pub struct CopilotDialect {
    copilot_home: Option<PathBuf>,
    steering_supported: bool,
    allow_all_config_id: Option<String>,
    allow_all_values: Vec<String>,
    allow_all_current: Option<String>,
    /// In-flight `Pending::SetConfig` for `allow_all`: `(requested_value, prev_value)`.
    allow_all_inflight: Option<(String, Option<String>)>,
    /// Value rejected or reverted by server policy so we never enter a retry loop.
    allow_all_rejected: Option<String>,
    model_config_id: Option<String>,
    effort: AcpEffortTracker,
    /// In-flight mid-turn `_session/steering` requests tracked outside `st.steers`
    /// so `dispatch.rs` delegates Copilot's `{"outcome":"injected"}` response to `on_steer_result`.
    steers: HashMap<u64, (u64, Prompt)>,
    seen_usage: HashMap<String, Usage>,
    usage_seeded: bool,
    usage_path: Option<PathBuf>,
    usage_offset: u64,
    usage_line_idx: usize,
    last_context_pct: Option<f64>,
}

impl Default for CopilotDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl CopilotDialect {
    pub fn new() -> Self {
        Self {
            copilot_home: None,
            steering_supported: false,
            allow_all_config_id: None,
            allow_all_values: Vec::new(),
            allow_all_current: None,
            allow_all_inflight: None,
            allow_all_rejected: None,
            model_config_id: None,
            effort: AcpEffortTracker::new("reasoning_effort"),
            steers: HashMap::new(),
            seen_usage: HashMap::new(),
            usage_seeded: false,
            usage_path: None,
            usage_offset: 0,
            usage_line_idx: 0,
            last_context_pct: None,
        }
    }

    fn desired_allow_all(&self, perm: &str) -> Option<&'static str> {
        let want = match perm {
            "bypass" => "on",
            "auto" => "auto",
            _ => "off",
        };
        if self.allow_all_values.is_empty()
            || self.allow_all_values.iter().any(|v| v == want)
        {
            return Some(want);
        }
        // If server only advertises boolean-style "on"/"off" without "auto", fall back cleanly.
        if want == "auto" && self.allow_all_values.iter().any(|v| v == "off") {
            return Some("off");
        }
        None
    }

    fn sync_allow_all(&mut self, st: &mut State) -> Option<Value> {
        if st.loading
            || st.session_id.is_none()
            || st.switching.is_some()
            || self.allow_all_inflight.is_some()
            || st
                .pending
                .values()
                .any(|p| matches!(p, Pending::SetConfig | Pending::SetModel | Pending::SetEffort))
        {
            return None;
        }
        let sid = st.session_id.clone()?;
        let cid = self.allow_all_config_id.clone().filter(|s| !s.is_empty())?;
        let want = self.desired_allow_all(&st.perm)?;
        if self.allow_all_rejected.as_deref() != Some(want) {
            self.allow_all_rejected = None;
        } else {
            return None;
        }
        if self.allow_all_current.as_deref() == Some(want) {
            return None;
        }
        let prev = self.allow_all_current.clone();
        self.allow_all_current = Some(want.to_string());
        self.allow_all_inflight = Some((want.to_string(), prev));
        Some(st.req(
            Pending::SetConfig,
            "session/set_config_option",
            json!({"sessionId": sid, "configId": cid, "value": want}),
        ))
    }

    fn absorb_allow_all(&mut self, v: &Value) {
        if let Some(arr) = v["configOptions"].as_array() {
            for opt in arr {
                let id = opt["id"].as_str().unwrap_or("");
                let cat = opt["category"].as_str().unwrap_or("");
                if !id.is_empty() && (id == "allow_all" || cat == "permissions") {
                    self.allow_all_config_id = Some(id.to_string());
                    self.allow_all_current = opt["currentValue"].as_str().map(str::to_string);
                    if let Some(opts) = opt["options"].as_array() {
                        let vals: Vec<String> = opts
                            .iter()
                            .filter_map(|o| {
                                o["value"]
                                    .as_str()
                                    .or_else(|| o.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            })
                            .collect();
                        if !vals.is_empty() {
                            self.allow_all_values = vals;
                        }
                    }
                }
            }
        }
        if let Some((cid, _)) = config_model_option(v) {
            self.model_config_id = Some(cid);
        }
    }

    fn events_file(&self, sid: &str) -> Option<PathBuf> {
        super::history::find_session_events(sid, self.copilot_home.as_deref())
    }

    /// Incrementally read newly appended lines from `events.jsonl` starting at `self.usage_offset`
    /// so we never synchronously re-read the entire log on every turn.
    fn read_incremental_events(
        &mut self,
        path: &Path,
    ) -> Option<(HashMap<String, Usage>, Option<f64>)> {
        let mut f = std::fs::File::open(path).ok()?;
        let len = f.metadata().ok()?.len();
        if self.usage_path.as_deref() != Some(path) || len < self.usage_offset {
            self.usage_path = Some(path.to_path_buf());
            self.usage_offset = 0;
            self.usage_line_idx = 0;
        }
        if len == self.usage_offset {
            return Some((HashMap::new(), None));
        }
        f.seek(SeekFrom::Start(self.usage_offset)).ok()?;
        let mut reader = BufReader::new(f);
        let mut raw_buf = Vec::new();
        let mut chunk = String::new();
        let mut bytes_consumed = 0u64;
        loop {
            raw_buf.clear();
            let n = reader.read_until(b'\n', &mut raw_buf).ok()?;
            if n == 0 {
                break;
            }
            if !raw_buf.ends_with(b"\n") {
                // Incomplete trailing line still being flushed by Copilot; leave offset before it.
                break;
            }
            bytes_consumed += n as u64;
            chunk.push_str(&String::from_utf8_lossy(&raw_buf));
        }
        if bytes_consumed == 0 {
            return Some((HashMap::new(), None));
        }
        self.usage_offset += bytes_consumed;
        let mut usages = HashMap::new();
        let mut ctx_pct: Option<f64> = None;
        for line in chunk.lines() {
            let idx = self.usage_line_idx;
            self.usage_line_idx += 1;
            let is_usage = line.contains("\"assistant.usage\"");
            let is_ctx = line.contains("\"session.usage_info\"");
            if !is_usage && !is_ctx {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match v["type"].as_str() {
                Some("assistant.usage") => {
                    let d = &v["data"];
                    let usage = Usage {
                        input_tokens: crate::stats::u(&d["inputTokens"])
                            .max(crate::stats::u(&d["input_tokens"])),
                        output_tokens: crate::stats::u(&d["outputTokens"])
                            .max(crate::stats::u(&d["output_tokens"])),
                        cache_read_tokens: crate::stats::u(&d["cacheReadTokens"])
                            .max(crate::stats::u(&d["cache_read_tokens"])),
                        cache_write_tokens: crate::stats::u(&d["cacheWriteTokens"])
                            .max(crate::stats::u(&d["cache_write_tokens"])),
                        cost_usd: 0.0,
                        credits: d["cost"].as_f64().unwrap_or(0.0),
                    };
                    if crate::stats::usage_tokens(&usage) > 0 || usage.credits > 0.0 {
                        let key = v["id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("line:{idx}"));
                        usages.insert(key, usage);
                    }
                }
                Some("session.usage_info") => {
                    let d = &v["data"];
                    let limit = d["tokenLimit"]
                        .as_f64()
                        .or_else(|| d["token_limit"].as_f64())
                        .unwrap_or(0.0);
                    let cur = d["currentTokens"]
                        .as_f64()
                        .or_else(|| d["current_tokens"].as_f64())
                        .unwrap_or(0.0);
                    if limit > 0.0 {
                        ctx_pct = Some((cur / limit * 100.0).clamp(0.0, 100.0));
                    }
                }
                _ => {}
            }
        }
        if let Some(pct) = ctx_pct {
            self.last_context_pct = Some(pct);
        }
        Some((usages, ctx_pct))
    }

    fn seed_usage(&mut self, st: &State, em: &Emitter) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(path) = self.events_file(sid) else {
            return;
        };
        let Some((usages, ctx_pct)) = self.read_incremental_events(&path) else {
            return;
        };
        self.seen_usage = usages;
        self.usage_seeded = true;
        if let Some(pct) = ctx_pct {
            em.context(pct);
        }
    }

    fn sync_usage(&mut self, st: &State, em: &Emitter) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(path) = self.events_file(sid) else {
            return;
        };
        let Some((latest, ctx_pct)) = self.read_incremental_events(&path) else {
            return;
        };
        if let Some(pct) = ctx_pct {
            em.context(pct);
        }
        let delta = if !self.usage_seeded {
            self.usage_seeded = true;
            if st.resumed {
                self.seen_usage = latest;
                None
            } else {
                diff_session_usage(&mut self.seen_usage, latest)
            }
        } else {
            diff_session_usage(&mut self.seen_usage, latest)
        };
        if let Some(out) = delta {
            if out.input_tokens + out.output_tokens + out.cache_read_tokens + out.cache_write_tokens
                > 0
                || out.credits > 1e-9
            {
                em.event(EventBody::Usage { usage: out });
            }
        }
    }
}

impl AcpDialect for CopilotDialect {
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

    fn probe_args(&self) -> Vec<String> {
        vec!["--acp".into(), "--stdio".into()]
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "GitHub Copilot"
    }

    fn login_command(&self) -> &'static str {
        "copilot login"
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
        self.copilot_home = spec.data_dir.clone().or_else(|| {
            spec.env
                .get("COPILOT_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
        self.effort.init(spec);
        self.allow_all_inflight = None;
        self.allow_all_rejected = None;
        self.steers.clear();
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}},
            "_meta": {
                "github.com/copilot": {
                    "interactive": true,
                    "approveReadOnlyShellCommands": true
                }
            }
        })
    }

    fn on_init_result(&mut self, _st: &mut State, r: &Value, _http_mcp_ok: bool) {
        self.steering_supported = r["_meta"]["steering"]["supported"].as_bool().unwrap_or(false);
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn allow_auto_authenticate_on_error(&self, _spec: &StartSpec) -> bool {
        false
    }

    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "plan" => MODE_PLAN,
            _ => MODE_AGENT,
        }
    }

    fn unmap_native_mode<'a>(&'a self, mode_id: &'a str, cur_perm: &str) -> &'a str {
        match mode_id {
            MODE_PLAN | "plan" => "plan",
            MODE_AGENT | "agent" | "default" => match cur_perm {
                "bypass" => "bypass",
                "auto" => "auto",
                _ => "default",
            },
            other => other,
        }
    }

    fn on_session_models(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
        is_new: bool,
        out: &mut Vec<Value>,
    ) {
        self.absorb_allow_all(r);
        let mut tracker = std::mem::take(&mut self.effort);
        tracker.on_session_models(self, st, spec, em, r, is_new, out);
        self.effort = tracker;
        if let Some(m) = self.sync_allow_all(st) {
            out.push(m);
        }
    }

    fn build_model_set(&self, st: &mut State, sid: &str, model: &str) -> Value {
        if let Some(cid) = self.model_config_id.as_deref() {
            st.req(
                Pending::SetModel,
                "session/set_config_option",
                json!({"sessionId": sid, "configId": cid, "value": model}),
            )
        } else {
            st.req(
                Pending::SetModel,
                "session/set_model",
                json!({"sessionId": sid, "modelId": model}),
            )
        }
    }

    fn on_model_switch_pre_replace(&mut self, st: &mut State, em: &Emitter, m: &str, r: &Value) {
        self.absorb_allow_all(r);
        self.effort.on_model_switch_pre_replace(st, em, m, r);
    }

    fn on_set_effort(&mut self, st: &mut State, effort: String) -> Option<Value> {
        self.effort.on_set_effort(st, effort)
    }

    fn on_set_effort_result(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        self.effort.on_set_effort_result(em, r);
    }

    fn on_set_effort_error(&mut self, _st: &mut State, em: &Emitter, msg: String) {
        self.effort.on_set_effort_error(em, msg);
    }

    fn on_set_config_result(&mut self, _st: &mut State, _em: &Emitter, r: &Value) {
        let inflight = self.allow_all_inflight.take();
        self.absorb_allow_all(r);
        if let Some((requested, _)) = inflight {
            if self.allow_all_current.as_deref() != Some(requested.as_str()) {
                // Policy reverted or clamped allow_all; stop retrying this target value.
                self.allow_all_rejected = Some(requested);
            } else {
                self.allow_all_rejected = None;
            }
        }
    }

    fn on_set_config_error(&mut self, _st: &mut State, _em: &Emitter, _msg: &str) {
        if let Some((requested, prev)) = self.allow_all_inflight.take() {
            self.allow_all_current = prev;
            self.allow_all_rejected = Some(requested);
        }
    }

    fn on_config_option_update(&mut self, st: &mut State, em: &Emitter, u: &Value) {
        if self.allow_all_inflight.is_none() {
            self.absorb_allow_all(u);
        } else if let Some((cid, _)) = config_model_option(u) {
            self.model_config_id = Some(cid);
        }
        self.effort.on_config_option_update(st, em, u);
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        let mut out = Vec::new();
        if let Some(m) = self.sync_allow_all(st) {
            out.push(m);
        }
        if let Some(m) = self.effort.next_outbound(st) {
            out.push(m);
        }
        out
    }

    fn on_before_send(&mut self, st: &mut State) -> Vec<Value> {
        self.drain_outbound(st)
    }

    fn supports_mid_turn_steer(&self, _st: &State, prompt: &Prompt) -> bool {
        self.steering_supported && prompt.images.is_empty() && !prompt.text.trim().is_empty()
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        _em: &Emitter,
        sid: String,
        seq: u64,
        next: Prompt,
    ) -> Option<Value> {
        let req = st.req(
            Pending::Steer,
            "_session/steering",
            json!({
                "sessionId": sid,
                "prompt": [{"type": "text", "text": next.text}],
            }),
        );
        if let Some(id) = req["id"].as_u64() {
            self.steers.insert(id, (seq, next));
        }
        Some(req)
    }

    fn on_steer_result(&mut self, st: &mut State, id: u64, r: &Value) {
        if let Some((seq, p)) = self.steers.remove(&id) {
            if r["outcome"].as_str() != Some("injected") {
                st.insert_queued(seq, p);
            }
        }
    }

    fn on_steer_error(&mut self, st: &mut State, id: u64) {
        if let Some((seq, p)) = self.steers.remove(&id) {
            st.insert_queued(seq, p);
        }
    }

    fn on_interrupt_prepare(&mut self, _st: &mut State, _em: &Emitter) -> DialectInterruptEffect {
        let had = !self.steers.is_empty();
        self.steers.clear();
        DialectInterruptEffect {
            had_active_state: had,
            outbound: vec![],
            had_clearing_steer: false,
            emitted_turn_end: false,
        }
    }

    fn on_prompt_aborted(&mut self, _st: &mut State, _out: &mut Vec<Value>) {
        self.steers.clear();
    }

    fn on_prompt_final_error_cleanup(&mut self) {
        self.steers.clear();
    }

    fn on_session_ready_usage(&mut self, st: &mut State, em: &Emitter, is_new: bool) {
        if is_new {
            self.usage_seeded = true;
        } else {
            self.seed_usage(st, em);
        }
    }

    fn read_context_usage(&self, _st: &State) -> Option<f64> {
        self.last_context_pct
    }

    fn on_prompt_done_usage(&mut self, st: &mut State, _spec: &StartSpec, em: &Emitter, _r: &Value) {
        self.sync_usage(st, em);
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        self.sync_usage(st, em);
    }
}
