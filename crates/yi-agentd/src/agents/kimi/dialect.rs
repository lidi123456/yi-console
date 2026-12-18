//! Kimi Code CLI ACP protocol dialect (`kimi acp`).

use crate::adapters::acp::{
    config_model_option, diff_session_usage, AcpDialect, Pending, State,
};
use crate::adapters::StartSpec;
use crate::agents::common::acp_effort::AcpEffortTracker;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use yi_proto::{EventBody, Usage};

pub struct KimiDialect {
    kimi_home: Option<PathBuf>,
    model_config_id: Option<String>,
    effort: AcpEffortTracker,
    seen_usage: HashMap<String, Usage>,
    usage_seeded: bool,
}

impl Default for KimiDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl KimiDialect {
    pub fn new() -> Self {
        Self {
            kimi_home: None,
            model_config_id: None,
            effort: AcpEffortTracker::new("thinking"),
            seen_usage: HashMap::new(),
            usage_seeded: false,
        }
    }

    fn wire_file(&self, sid: &str) -> Option<PathBuf> {
        super::history::find_session_wire(sid, self.kimi_home.as_deref())
    }

    fn seed_usage(&mut self, st: &State) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(text) = self.wire_file(sid).and_then(|p| std::fs::read_to_string(p).ok()) else {
            return;
        };
        self.seen_usage = super::stats::session_usage(&text);
        self.usage_seeded = true;
    }

    fn sync_usage(&mut self, st: &State, em: &Emitter) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(text) = self.wire_file(sid).and_then(|p| std::fs::read_to_string(p).ok()) else {
            return;
        };
        let latest = super::stats::session_usage(&text);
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
            {
                em.event(EventBody::Usage { usage: out });
            }
        }
    }
}

impl AcpDialect for KimiDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn acp_arg(&self) -> &'static str {
        "acp"
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "Kimi Code"
    }

    fn login_command(&self) -> &'static str {
        "kimi login"
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}}
        })
    }

    fn open_session_request(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
        let mcp = self.filter_mcp_servers(st, spec, em);
        match &spec.resume {
            Some(sid) if !spec.replay && st.can_resume => {
                crate::adapters::acp::resume_session(st, spec, mcp, sid)
            }
            Some(sid) => crate::adapters::acp::load_session(st, spec, mcp, sid),
            None => crate::adapters::acp::new_session(st, spec, mcp),
        }
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
        self.kimi_home = spec.data_dir.clone().or_else(|| {
            spec.env
                .get("KIMI_CODE_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });
        self.effort.init(spec);
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn allow_auto_authenticate_on_error(&self, _spec: &StartSpec) -> bool {
        false
    }

    /// Kimi Code 2.10.1 ACP modes:
    /// - `default`: manual approvals
    /// - `yolo`: Ask When Needed (routine edits/commands auto-run; risky actions still ask)
    /// - `plan`: read-only planning
    /// - `auto`: Never Ask (unattended bypass)
    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "acceptEdits" => "yolo",
            "plan" => "plan",
            "bypass" => "auto",
            _ => "default",
        }
    }

    fn unmap_native_mode<'a>(&'a self, mode_id: &'a str, _cur_perm: &str) -> &'a str {
        match mode_id {
            "yolo" => "acceptEdits",
            "plan" => "plan",
            "auto" => "bypass",
            "default" => "default",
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
        if let Some((cid, _)) = config_model_option(r) {
            self.model_config_id = Some(cid);
        }
        let mut tracker = std::mem::take(&mut self.effort);
        tracker.on_session_models(self, st, spec, em, r, is_new, out);
        self.effort = tracker;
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
        if let Some((cid, _)) = config_model_option(r) {
            self.model_config_id = Some(cid);
        }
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

    fn on_config_option_update(&mut self, st: &mut State, em: &Emitter, u: &Value) {
        if let Some((cid, _)) = config_model_option(u) {
            self.model_config_id = Some(cid);
        }
        self.effort.on_config_option_update(st, em, u);
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        self.effort.next_outbound(st).into_iter().collect()
    }

    fn on_session_ready_usage(&mut self, st: &mut State, _em: &Emitter, is_new: bool) {
        if is_new {
            self.usage_seeded = true;
        } else {
            self.seed_usage(st);
        }
    }

    fn on_prompt_done_usage(&mut self, st: &mut State, _spec: &StartSpec, em: &Emitter, _r: &Value) {
        self.sync_usage(st, em);
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        self.sync_usage(st, em);
    }
}
