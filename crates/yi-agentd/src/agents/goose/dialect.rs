//! Goose ACP protocol dialect (`goose acp`).

use crate::adapters::acp::{
    config_model_option, diff_session_usage, AcpDialect, Pending, State,
};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use yi_proto::{EventBody, Usage};

#[derive(Default)]
pub struct GooseDialect {
    model_config_id: Option<String>,
    db_path: PathBuf,
    seen_usage: HashMap<String, Usage>,
    usage_seeded: bool,
}

impl GooseDialect {
    pub fn new() -> Self {
        Self {
            db_path: super::history::goose_db_path(),
            ..Default::default()
        }
    }

    fn absorb_config_options(&mut self, v: &Value) {
        if let Some((cid, _)) = config_model_option(v) {
            self.model_config_id = Some(cid);
        }
    }

    fn seed_usage(&mut self, st: &State) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        if !self.db_path.is_file() {
            return;
        }
        if let Some(snap) = super::stats::session_usage_from_db(&self.db_path, sid) {
            self.seen_usage = snap;
            self.usage_seeded = true;
        }
    }

    fn sync_usage(&mut self, st: &State, em: &Emitter) {
        let Some(sid) = st.session_id.as_deref() else {
            return;
        };
        let Some(latest) = super::stats::session_usage_from_db(&self.db_path, sid) else {
            return;
        };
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
                || out.cost_usd > 0.0
            {
                em.event(EventBody::Usage { usage: out });
            }
        }
    }
}

impl AcpDialect for GooseDialect {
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
        "Goose"
    }

    fn login_command(&self) -> &'static str {
        "goose configure"
    }

    fn launch_env(&self, _spec: &StartSpec, env: &mut BTreeMap<String, String>) {
        // When secrets are managed in non-empty `secrets.yaml` and the host did not explicitly
        // configure `GOOSE_DISABLE_KEYRING`, tell Goose not to block on OS keyring prompts.
        if super::provider_auth::should_disable_keyring(env) {
            env.insert("GOOSE_DISABLE_KEYRING".into(), "true".into());
        }
    }

    fn init_state(&mut self, st: &mut State, _spec: &StartSpec) {
        st.native_modes = true;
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

    fn allow_auto_authenticate_on_error(&self, _spec: &StartSpec) -> bool {
        false
    }

    /// Goose 1.63 ACP availableModes:
    /// - `approve`: ask before every tool call (Yi Console `default`)
    /// - `smart_approve`: ask only for sensitive actions (Yi Console `auto`)
    /// - `auto`: automatically approve all tool calls (Yi Console `bypass`)
    fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
        match perm {
            "auto" => "smart_approve",
            "bypass" => "auto",
            _ => "approve",
        }
    }

    fn unmap_native_mode<'a>(&'a self, mode_id: &'a str, _cur_perm: &str) -> &'a str {
        match mode_id {
            "approve" => "default",
            "smart_approve" => "auto",
            "auto" => "bypass",
            "chat" => "plan",
            other => other,
        }
    }

    fn format_auth_error(&self, _st: &State, _spec: &StartSpec, msg: &str) -> String {
        if msg.contains("GOOSE_PROVIDER")
            || msg.contains("Failed to resolve provider")
            || msg.contains("Configuration value not found")
        {
            return format!(
                "{msg}\nConfigure a provider API key for Goose in Account Manager or run `goose configure`."
            );
        }
        if crate::adapters::acp::is_auth_error(msg) {
            format!("{msg}\nRun `goose configure` or update your provider API key in Account Manager.")
        } else {
            msg.to_string()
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
        self.absorb_config_options(r);
        let models = crate::adapters::acp::parse_models(r);
        let current = config_model_option(r)
            .and_then(|(_, cur)| cur)
            .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        let wanted = want.filter(|w| listed(w));
        em.models(models);
        st.model_current = current.clone();
        match (wanted, &current) {
            (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                out.push(crate::adapters::acp::set_model_with_dialect(st, self, &w));
            }
            (_, Some(c)) => em.model(c),
            _ => {}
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

    fn on_config_option_update(&mut self, st: &mut State, em: &Emitter, u: &Value) {
        if st.loading || st.session_id.is_none() {
            return;
        }
        if let Some((cid, cur)) = config_model_option(u) {
            self.model_config_id = Some(cid);
            if st.switching.is_none() && st.queued_model.is_none() {
                if let Some(m) = cur {
                    if st.model_current.as_deref() != Some(m.as_str()) {
                        st.model_current = Some(m.clone());
                        em.model(&m);
                    }
                }
            }
        }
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

    #[test]
    fn unmaps_goose_native_modes_back_to_canonical_permissions() {
        let d = GooseDialect::new();
        assert_eq!(d.unmap_native_mode("approve", "default"), "default");
        assert_eq!(d.unmap_native_mode("smart_approve", "default"), "auto");
        assert_eq!(d.unmap_native_mode("auto", "default"), "bypass");
        assert_eq!(d.unmap_native_mode("chat", "default"), "plan");
        assert_eq!(d.unmap_native_mode("custom", "default"), "custom");
    }
}
