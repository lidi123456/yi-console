//! TRAE ACP protocol dialect (`traecli acp serve`).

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
        // TRAE exits immediately if `TRAE_HOME` or `TRAECLI_HOME` points to a missing directory.
        let mut created = false;
        for var in ["TRAE_HOME", "TRAECLI_HOME"] {
            if let Some(dir) = env
                .get(var)
                .filter(|s| !s.trim().is_empty())
                .map(|d| crate::paths::expand(d))
            {
                let _ = std::fs::create_dir_all(dir);
                created = true;
            }
        }
        if !created {
            if let Some(dir) = spec.data_dir.as_ref() {
                let _ = std::fs::create_dir_all(dir);
            }
        }
    }

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "TRAE"
    }

    fn login_command(&self) -> &'static str {
        "traecli login"
    }

    fn format_auth_error(&self, _st: &State, spec: &StartSpec, msg: &str) -> String {
        let clean = super::accounts::scrub_trae_secrets(msg, &spec.env);
        let low = clean.to_ascii_lowercase();
        if crate::adapters::acp::is_auth_error(&clean)
            || low.contains("not logged in")
            || low.contains("not signed in")
            || low.contains("pat login failed")
        {
            format!(
                "{clean}\nRun `{}` on this machine to sign in first",
                self.login_command()
            )
        } else {
            clean
        }
    }

    fn format_exit_message(
        &self,
        _st: &State,
        _killed: bool,
        _fatal_present: bool,
        _pre_exit_stderr: &[String],
        env: &BTreeMap<String, String>,
        _display_name: &str,
        msg: Option<String>,
    ) -> Option<String> {
        msg.map(|m| super::accounts::scrub_trae_secrets(&m, env))
    }

    fn init_state(&mut self, st: &mut State, spec: &StartSpec) {
        st.native_modes = true;
        self.trae_home = spec
            .env
            .get("TRAECLI_HOME")
            .filter(|s| !s.trim().is_empty())
            .map(|d| crate::paths::expand(d))
            .or_else(|| spec.data_dir.clone())
            .or_else(|| {
                spec.env
                    .get("TRAE_HOME")
                    .filter(|s| !s.trim().is_empty())
                    .map(|d| crate::paths::expand(d))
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

    /// TRAE ACP permission modes: `default`, `plan`, `auto`, `bypass_permissions`.
    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "plan" => "plan",
            "auto" => "auto",
            "bypass" => "bypass_permissions",
            _ => "default",
        }
    }

    fn unmap_native_mode<'a>(&'a self, mode_id: &'a str, _cur_perm: &str) -> &'a str {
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

#[cfg(test)]
mod tests {
    use super::*;
    use yi_proto::{AgentId, SessionMode, ToolKind};

    fn trae_spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin(super::super::ID)),
            tool: ToolKind::Acp,
            mode: SessionMode::Structured,
            cwd: "/tmp".into(),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: "traecli".into(),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 80,
            rows: 24,
            tmux: None,
            session_id: None,
            env: BTreeMap::new(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: BTreeMap::new(),
            display_name: "TRAE".into(),
            sample_process_tree: false,
        }
    }

    #[test]
    fn trae_dialect_display_name_env_dirs_and_traecli_home_priority() {
        let tmp = tempfile::tempdir().unwrap();
        let home_dir = tmp.path().join("t-home");
        let cli_dir = tmp.path().join("t-cli");
        let mut spec = trae_spec();
        spec.env
            .insert("TRAE_HOME".into(), home_dir.display().to_string());
        spec.env
            .insert("TRAECLI_HOME".into(), cli_dir.display().to_string());
        spec.data_dir = Some(tmp.path().join("fallback"));

        let mut d = TraeDialect::new();
        assert_eq!(d.display_name(&spec), "TRAE");

        let mut launch_env = spec.env.clone();
        d.launch_env(&spec, &mut launch_env);
        assert!(home_dir.is_dir());
        assert!(cli_dir.is_dir());

        let mut st = State::default();
        d.init_state(&mut st, &spec);
        assert_eq!(d.trae_home.as_deref(), Some(cli_dir.as_path()));
    }

    #[test]
    fn trae_dialect_scrubs_secrets_in_auth_and_exit_errors_keeping_paths_readable() {
        let mut spec = trae_spec();
        spec.env.insert("TRAE_HOME".into(), "/var/profiles/p1".into());
        spec.env.insert("TRAECLI_HOME".into(), "/var/profiles/p1".into());
        spec.env
            .insert("TRAECLI_HOST".into(), "https://corp.trae.example".into());
        spec.env.insert(
            "TRAECLI_PERSONAL_ACCESS_TOKEN".into(),
            "pat_super_secret_999".into(),
        );
        spec.env
            .insert("CUSTOM_API_KEY".into(), "custom_key_7777".into());

        let d = TraeDialect::new();
        let st = State::default();

        let auth_msg = d.format_auth_error(
            &st,
            &spec,
            "PAT login failed at https://corp.trae.example in /var/profiles/p1 with pat_super_secret_999",
        );
        assert!(auth_msg.contains("https://corp.trae.example"));
        assert!(auth_msg.contains("/var/profiles/p1"));
        assert!(!auth_msg.contains("pat_super_secret_999"));
        assert!(auth_msg.contains("[REDACTED]"));
        assert!(auth_msg.contains("Run `traecli login`"));

        let exit_msg = d
            .format_exit_message(
                &st,
                false,
                false,
                &[],
                &spec.env,
                "TRAE",
                Some("stderr leaked custom_key_7777 for https://corp.trae.example".into()),
            )
            .unwrap();
        assert!(exit_msg.contains("https://corp.trae.example"));
        assert!(!exit_msg.contains("custom_key_7777"));
        assert!(exit_msg.contains("[REDACTED]"));
    }
}
