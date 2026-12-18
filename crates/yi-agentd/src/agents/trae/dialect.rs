//! TRAE CLI ACP protocol dialect (`traecli acp serve`).

use crate::adapters::acp::{
    config_model_option, diff_session_usage, AcpDialect, Pending, State,
};
use crate::adapters::StartSpec;
use crate::agents::common::acp_effort::AcpEffortTracker;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use yi_proto::{EventBody, Usage};

pub struct TraeDialect {
    trae_home: Option<PathBuf>,
    model_config_id: Option<String>,
    effort: AcpEffortTracker,
    seen_usage: HashMap<String, Usage>,
    usage_seeded: bool,
}

impl Default for TraeDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl TraeDialect {
    pub fn new() -> Self {
        Self {
            trae_home: None,
            model_config_id: None,
            effort: AcpEffortTracker::new("reasoning_effort"),
            seen_usage: HashMap::new(),
            usage_seeded: false,
        }
    }

    fn rollout_file(&self, sid: &str) -> Option<PathBuf> {
        super::history::find_trae_file(sid, self.trae_home.as_deref())
    }

    fn seed_usage(&mut self, st: &State) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(text) = self
            .rollout_file(sid)
            .and_then(|p| std::fs::read_to_string(p).ok())
        else {
            return;
        };
        self.seen_usage = super::stats::session_usage(&text);
        self.usage_seeded = true;
    }

    fn sync_usage(&mut self, st: &State, em: &Emitter) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(text) = self
            .rollout_file(sid)
            .and_then(|p| std::fs::read_to_string(p).ok())
        else {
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
            if out.input_tokens
                + out.output_tokens
                + out.cache_read_tokens
                + out.cache_write_tokens
                > 0
            {
                em.event(EventBody::Usage { usage: out });
            }
        }
    }
}

impl AcpDialect for TraeDialect {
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

    fn probe_args(&self) -> Vec<String> {
        vec!["acp".into(), "serve".into()]
    }

    fn launch_env(&self, spec: &StartSpec, env: &mut BTreeMap<String, String>) {
        // TRAE CLI exits immediately if `TRAE_HOME` points to a directory that does not exist yet.
        let home = env
            .get("TRAE_HOME")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| spec.data_dir.clone());
        if let Some(dir) = home {
            let _ = std::fs::create_dir_all(&dir);
        }
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "TRAE CLI"
    }

    fn login_command(&self) -> &'static str {
        "traecli login"
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
        self.trae_home = spec.data_dir.clone().or_else(|| {
            spec.env
                .get("TRAE_HOME")
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });
        self.effort.init(spec);
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}}
        })
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn allow_auto_authenticate_on_error(&self, spec: &StartSpec) -> bool {
        spec.auth_method.is_some()
    }

    /// TRAE CLI ACP permission modes: `default`, `plan`, `auto`, `bypass_permissions`.
    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "plan" => "plan",
            "auto" => "auto",
            "bypass" => "bypass_permissions",
            _ => "default",
        }
    }

    fn unmap_native_mode<'a>(&self, mode_id: &'a str, _cur_perm: &str) -> &'a str {
        match mode_id {
            "bypass_permissions" => "bypass",
            "plan" => "plan",
            "auto" => "auto",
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
