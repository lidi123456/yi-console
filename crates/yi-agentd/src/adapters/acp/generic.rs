//! Helpers for user-configured generic ACP agents (`"acp:<slug>"` / legacy `ToolKind::Acp`).

use super::{
    fallback_to_new_session, is_auth_error, load_session, new_session, prompt_usage,
    resume_session, set_model_with_dialect, Pending, State,
};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use yi_proto::{ErrorDetail, EventBody, Usage};

pub const STARTUP_STDOUT_CAP: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GenericEffortOption {
    pub(crate) config_id: String,
    pub(crate) current: Option<String>,
    pub(crate) levels: Vec<String>,
    pub(crate) default_value: Option<String>,
}

#[derive(Default)]
pub(super) struct GenericState {
    pub(super) enabled: bool,
    /// Server advertised `agentCapabilities.loadSession == true`
    pub(super) can_load: bool,
    /// Server advertised `agentCapabilities.mcpCapabilities.http == true`
    pub(super) http_mcp_ok: bool,
    /// Only emit the non-fatal HTTP MCP skipped notice once per launch
    pub(super) http_mcp_warned: bool,
    /// Server exposes models via ACP `configOptions` (switch via `session/set_config_option`)
    pub(super) config_model: bool,
    /// Whether `-32601` fallback from `session/set_model` to `session/set_config_option` has been tried
    pub(super) model_fallback_tried: bool,
    /// Actual `configOptions[].id` reported by the server for model selection
    pub(super) model_config_id: String,
    /// Actual `configOptions[].id` reported by the server for mode selection (when legacy `modes` is absent)
    pub(super) mode_config_id: Option<String>,
    /// Thinking effort chosen in Yi Console (`None` = use agent default)
    pub(super) effort: Option<String>,
    /// Reset effort back to the server's default sentinel once the session settles
    pub(super) reset_effort: bool,
    /// Actual `configOptions[].id` reported by the server for thought level
    pub(super) effort_config_id: String,
    /// Non-default effort levels offered for the active model
    pub(super) effort_levels: Vec<String>,
    /// Raw default sentinel value offered by the server (e.g. `"default"`), if any
    pub(super) effort_default: Option<String>,
    /// Raw ACP `currentValue` of the effort option
    pub(super) effort_current: Option<String>,
    /// In-flight `Pending::SetEffort`: `(target_hub_effort, prev_raw_current)`
    pub(super) effort_inflight: Option<(Option<String>, Option<String>)>,
    /// Cumulative USD cost observed via `usage_update`
    pub(super) seen_cost_usd: f64,
    /// Incremental USD cost accumulated during the active turn
    pub(super) turn_cost_usd: f64,
    /// Incremental credits accumulated during the active turn
    pub(super) turn_credits: f64,
    /// Non-JSON stdout lines buffered while waiting for handshake completion
    pub(super) startup_stdout_tail: VecDeque<String>,
    /// Auth method IDs/names reported by `initialize` (for helpful login diagnostics)
    pub(super) auth_methods: Vec<String>,
}

impl GenericState {
    pub(super) fn push_startup_stdout(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.startup_stdout_tail.len() >= STARTUP_STDOUT_CAP {
            self.startup_stdout_tail.pop_front();
        }
        self.startup_stdout_tail.push_back(trimmed.to_string());
    }

    pub(super) fn clear_effort_options(&mut self) {
        self.effort_levels.clear();
        self.effort_default = None;
        self.effort_current = None;
    }
}

fn flatten_option_entries(opt: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    for entry in opt["options"].as_array().into_iter().flatten() {
        if let Some(group) = entry["options"].as_array() {
            out.extend(group.iter());
        } else {
            out.push(entry);
        }
    }
    out
}

fn find_config_option<'a>(v: &'a Value, category: &str, fallback_ids: &[&str]) -> Option<&'a Value> {
    let arr = v["configOptions"].as_array()?;
    arr.iter()
        .find(|o| o["category"].as_str() == Some(category))
        .or_else(|| {
            arr.iter().find(|o| {
                o["id"]
                    .as_str()
                    .is_some_and(|id| fallback_ids.iter().any(|cand| id.eq_ignore_ascii_case(cand)))
            })
        })
}

pub(crate) fn config_model_option(v: &Value) -> Option<(String, Option<String>)> {
    let opt = find_config_option(v, "model", &["model"])?;
    let cid = opt["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("model")
        .to_string();
    let current = opt["currentValue"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((cid, current))
}

pub(crate) fn config_effort_option(v: &Value) -> Option<GenericEffortOption> {
    let opt = find_config_option(
        v,
        "thought_level",
        &["thought_level", "effort", "reasoning_effort", "thinking"],
    )?;
    let config_id = opt["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    let current = opt["currentValue"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut levels = Vec::new();
    let mut default_value = None;
    for item in flatten_option_entries(opt) {
        let Some(val) = item["value"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if val.eq_ignore_ascii_case("default") {
            if default_value.is_none() {
                default_value = Some(val.to_string());
            }
        } else if !levels.iter().any(|existing| existing == val) {
            levels.push(val.to_string());
        }
    }
    Some(GenericEffortOption {
        config_id,
        current,
        levels,
        default_value,
    })
}

pub(crate) fn config_mode_option(v: &Value) -> Option<(String, Option<String>, Option<String>)> {
    let opt = find_config_option(v, "mode", &["mode"])?;
    let config_id = opt["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("mode")
        .to_string();
    let values: Vec<&str> = flatten_option_entries(opt)
        .into_iter()
        .filter_map(|item| item["value"].as_str().filter(|s| !s.is_empty()))
        .collect();
    let plan = values
        .iter()
        .find(|id| id.to_ascii_lowercase().contains("plan"))
        .map(|s| (*s).to_string());
    let base = opt["currentValue"]
        .as_str()
        .filter(|m| !m.is_empty() && !m.to_ascii_lowercase().contains("plan"))
        .map(str::to_string)
        .or_else(|| {
            values
                .iter()
                .find(|id| !id.to_ascii_lowercase().contains("plan"))
                .map(|s| (*s).to_string())
        });
    Some((config_id, plan, base))
}

fn config_mode_current(v: &Value) -> Option<String> {
    let opt = find_config_option(v, "mode", &["mode"])?;
    opt["currentValue"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn raw_to_hub_effort(raw: Option<&str>, default_val: Option<&str>) -> Option<String> {
    let val = raw.filter(|s| !s.is_empty())?;
    if val.eq_ignore_ascii_case("default") || default_val.is_some_and(|d| d == val) {
        None
    } else {
        Some(val.to_string())
    }
}

pub(super) fn read_generic_effort(gs: &mut GenericState, v: &Value) -> bool {
    if !v["configOptions"].is_array() {
        return false;
    }
    if let Some(opt) = config_effort_option(v) {
        gs.effort_config_id = if opt.config_id.is_empty() {
            "thought_level".to_string()
        } else {
            opt.config_id
        };
        gs.effort_levels = opt.levels;
        gs.effort_default = opt.default_value;
        gs.effort_current = opt.current;
    } else {
        gs.clear_effort_options();
    }
    true
}

pub(super) fn next_generic_effort(gs: &mut GenericState, st: &mut State) -> Option<Value> {
    if !gs.enabled
        || st.loading
        || st.session_id.is_none()
        || st.switching.is_some()
        || st
            .pending
            .values()
            .any(|p| matches!(p, Pending::SetModel | Pending::SetEffort))
    {
        return None;
    }
    let config_id = if gs.effort_config_id.is_empty() {
        return None;
    } else {
        gs.effort_config_id.as_str()
    };
    let sid = st.session_id.clone()?;
    if let Some(want) = gs.effort.clone() {
        if !gs.effort_levels.iter().any(|l| l == &want) {
            return None;
        }
        if gs.effort_current.as_deref() == Some(want.as_str()) {
            return None;
        }
        let prev_raw = gs.effort_current.clone();
        gs.effort_current = Some(want.clone());
        gs.effort_inflight = Some((Some(want.clone()), prev_raw));
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": sid, "configId": config_id, "value": want}),
        ));
    }
    if gs.reset_effort {
        gs.reset_effort = false;
        let def = gs.effort_default.clone()?;
        if gs.effort_current.as_deref() == Some(def.as_str()) {
            return None;
        }
        let prev_raw = gs.effort_current.clone();
        gs.effort_current = Some(def.clone());
        gs.effort_inflight = Some((None, prev_raw));
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": sid, "configId": config_id, "value": def}),
        ));
    }
    None
}

pub(super) fn apply_generic_config_update(
    gs: &mut GenericState,
    st: &mut State,
    em: &Emitter,
    u: &Value,
) {
    if st.loading || st.session_id.is_none() {
        return;
    }
    let switching = st.switching.is_some() || st.queued_model.is_some();
    let model_opt = config_model_option(u);
    if let Some((cid, _)) = &model_opt {
        gs.config_model = true;
        gs.model_config_id = cid.clone();
    }
    if !switching && gs.effort_inflight.is_none() && read_generic_effort(gs, u) {
        if let Some(cur_model) = model_opt
            .as_ref()
            .and_then(|(_, cur)| cur.clone())
            .or_else(|| st.model_current.clone())
        {
            em.model_efforts(&cur_model, gs.effort_levels.clone());
        }
        if gs
            .effort
            .as_deref()
            .is_some_and(|e| !gs.effort_levels.iter().any(|l| l == e))
        {
            gs.effort = None;
        }
    }
    if let Some((_, Some(cur))) = &model_opt {
        if !switching {
            st.model_current = Some(cur.clone());
            em.model(cur);
        }
    }
    if let Some((cid, plan, base)) = config_mode_option(u) {
        gs.mode_config_id = Some(cid);
        if plan.is_some() {
            st.plan_mode = plan;
        }
        if base.is_some() {
            st.base_mode = base;
        }
        if let Some(cur_mode) = config_mode_current(u) {
            let is_plan = cur_mode.to_ascii_lowercase().contains("plan");
            if is_plan != (st.perm == "plan") {
                st.perm = if is_plan { "plan".into() } else { "default".into() };
                em.permission_mode(&st.perm);
            }
        }
    }
}

pub(super) fn handle_generic_effort_error(gs: &mut GenericState, em: &Emitter, msg: String) {
    let inflight = gs.effort_inflight.take();
    let (failed_target, prev_raw) = match inflight {
        Some((target, prev)) => (target, prev),
        None => (gs.effort.clone(), None),
    };
    let still_active = gs.effort == failed_target;
    if still_active {
        let restored = raw_to_hub_effort(prev_raw.as_deref(), gs.effort_default.as_deref());
        gs.effort = restored.clone();
        gs.effort_current = prev_raw;
        gs.reset_effort = false;
        em.effort_replaced(failed_target.as_deref(), restored.as_deref());
    }
    em.event(EventBody::error_coded(
        ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
        format!("Failed to set thinking level: {msg}"),
    ));
}

pub(super) fn generic_usage_update(gs: &mut GenericState, st: &State, u: &Value) {
    let Some(amount) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) else {
        return;
    };
    let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
    if st.loading {
        if currency.eq_ignore_ascii_case("usd") {
            gs.seen_cost_usd = gs.seen_cost_usd.max(amount);
        }
        return;
    }
    if currency.eq_ignore_ascii_case("usd") {
        let delta = if amount >= gs.seen_cost_usd {
            amount - gs.seen_cost_usd
        } else {
            amount
        };
        gs.seen_cost_usd = amount;
        if delta > 0.0 {
            gs.turn_cost_usd += delta;
        }
    } else if currency.is_empty()
        || currency.eq_ignore_ascii_case("credit")
        || currency.eq_ignore_ascii_case("credits")
    {
        gs.turn_credits += amount;
    }
}

pub(super) fn take_generic_prompt_usage(gs: &mut GenericState, r: &Value) -> Option<Usage> {
    let cost_usd = std::mem::take(&mut gs.turn_cost_usd);
    let credits = std::mem::take(&mut gs.turn_credits);
    let mut usage = prompt_usage(&r["usage"]).unwrap_or_default();
    if cost_usd > 0.0 {
        usage.cost_usd += cost_usd;
    }
    if credits > 0.0 {
        usage.credits += credits;
    }
    let any = usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        > 0
        || usage.cost_usd > 0.0
        || usage.credits > 0.0;
    any.then_some(usage)
}

pub(super) fn filter_mcp_servers(gs: &mut GenericState, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
    if !spec.acp_pass_mcp {
        return vec![];
    }
    if gs.http_mcp_ok {
        return spec.mcp_servers.clone();
    }
    let mut kept = Vec::with_capacity(spec.mcp_servers.len());
    let mut skipped_names = Vec::new();
    for srv in &spec.mcp_servers {
        if srv["type"] == "http" {
            if let Some(name) = srv["name"].as_str() {
                skipped_names.push(name.to_string());
            }
        } else {
            kept.push(srv.clone());
        }
    }
    if !skipped_names.is_empty() && !gs.http_mcp_warned {
        gs.http_mcp_warned = true;
        let agent = spec
            .acp_agent_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("ACP agent");
        let list = skipped_names.join(", ");
        em.event(EventBody::system_coded(
            ErrorDetail::new("acp.httpMcpSkipped")
                .param("name", agent)
                .param("servers", list.clone()),
            format!(
                "{agent} does not advertise HTTP MCP support; skipped HTTP MCP server(s): {list}"
            ),
        ));
    }
    kept
}

pub(super) fn format_startup_diagnostics(
    stderr: &[String],
    stdout: &VecDeque<String>,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let mut sections = Vec::new();
    if !stderr.is_empty() {
        let joined = crate::acp_agents::scrub_secrets(&stderr.join("\n"), env);
        sections.push(format!("stderr:\n{}", crate::util::truncate(&joined, 2000)));
    }
    if !stdout.is_empty() {
        let lines: Vec<&str> = stdout.iter().map(String::as_str).collect();
        let joined = crate::acp_agents::scrub_secrets(&lines.join("\n"), env);
        sections.push(format!(
            "non-JSON stdout:\n{}",
            crate::util::truncate(&joined, 2000)
        ));
    }
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

pub(super) fn format_auth_error(spec: &StartSpec, auth_methods: &[String], msg: &str) -> String {
    if !is_auth_error(msg) {
        return msg.to_string();
    }
    let mut out = msg.to_string();
    if let Some(hint) = spec
        .acp_login_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("\nRun `{hint}` on this machine to sign in first"));
    } else {
        out.push_str(
            "\nSign in with this agent's CLI on this machine first, or configure its environment variables",
        );
    }
    if !auth_methods.is_empty() {
        out.push_str(&format!(" (auth methods: {})", auth_methods.join(", ")));
    }
    out
}

/// Custom user-configured ACP agent dialect (`"acp:<slug>"`) owning all generic ACP state.
pub struct GenericAcpDialect {
    pub(super) state: GenericState,
}

impl Default for GenericAcpDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl GenericAcpDialect {
    pub fn new() -> Self {
        Self {
            state: GenericState {
                enabled: true,
                ..Default::default()
            },
        }
    }
}

impl super::dialect::AcpDialect for GenericAcpDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn build_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = spec.extra_args.clone();
        if spec.permission_mode == "bypass" {
            a.extend(spec.acp_bypass_args.iter().cloned());
        }
        a
    }

    fn launch_env(&self, spec: &StartSpec, env: &mut BTreeMap<String, String>) {
        if spec.permission_mode == "bypass" {
            for (k, v) in &spec.acp_bypass_env {
                env.insert(k.clone(), v.clone());
            }
        }
    }

    fn display_name<'a>(&self, spec: &'a StartSpec) -> &'a str {
        spec.acp_agent_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| spec.acp_agent_id.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("ACP")
    }

    fn init_state(&mut self, _st: &mut State, spec: &StartSpec) {
        self.state.enabled = true;
        self.state.effort = spec.effort.clone().filter(|e| !e.is_empty());
        self.state.reset_effort =
            spec.resume.is_some() && spec.effort.as_deref().map_or(true, str::is_empty);
    }

    fn client_capabilities(&self) -> Value {
        json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}}
        })
    }

    fn startup_timeout(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(60))
    }

    fn on_startup_timeout(
        &self,
        _st: &State,
        _spec: &StartSpec,
        stderr: &[String],
        env: &BTreeMap<String, String>,
        display_name: &str,
    ) -> (String, Option<ErrorDetail>) {
        let diag = format_startup_diagnostics(stderr, &self.state.startup_stdout_tail, env);
        match diag {
            Some(d) => (
                format!("{display_name} did not complete ACP handshake within 60 seconds.\n{d}"),
                Some(
                    ErrorDetail::new("acp.startupTimeoutDiag")
                        .param("name", display_name)
                        .param("diagnostics", d),
                ),
            ),
            None => (
                format!("{display_name} did not complete ACP handshake within 60 seconds. Check command, arguments, sign-in, and network."),
                Some(ErrorDetail::new("acp.startupTimeout").param("name", display_name)),
            ),
        }
    }

    fn on_non_json_stdout(&mut self, st: &mut State, line: &str) {
        if st.session_id.is_none() {
            self.state.push_startup_stdout(line);
        }
    }

    fn filter_mcp_servers(&mut self, _st: &mut State, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
        filter_mcp_servers(&mut self.state, spec, em)
    }

    fn open_session_request(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
        let mcp = filter_mcp_servers(&mut self.state, spec, em);
        match &spec.resume {
            Some(sid) => {
                if !spec.replay && st.can_resume {
                    resume_session(st, spec, mcp, sid)
                } else if self.state.can_load {
                    load_session(st, spec, mcp, sid)
                } else {
                    fallback_to_new_session(st, spec, em, mcp, true)
                }
            }
            None => new_session(st, spec, mcp),
        }
    }

    fn on_resume_error(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        _msg: &str,
    ) -> Result<Vec<Value>, String> {
        let mcp = filter_mcp_servers(&mut self.state, spec, em);
        if self.state.can_load {
            if let Some(sid) = spec.resume.as_deref() {
                return Ok(vec![load_session(st, spec, mcp, sid)]);
            }
        }
        Ok(vec![fallback_to_new_session(st, spec, em, mcp, false)])
    }

    fn build_mode_set(&self, st: &mut State, sid: &str, target: &str) -> Value {
        if let Some(cid) = self.state.mode_config_id.as_deref() {
            return st.req(
                Pending::Other,
                "session/set_config_option",
                json!({"sessionId": sid, "configId": cid, "value": target}),
            );
        }
        st.req(
            Pending::Other,
            "session/set_mode",
            json!({"sessionId": sid, "modeId": target}),
        )
    }

    fn build_model_set(&self, st: &mut State, sid: &str, model: &str) -> Value {
        if self.state.config_model {
            let cid = if self.state.model_config_id.is_empty() {
                "model"
            } else {
                self.state.model_config_id.as_str()
            };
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

    fn on_set_model_error_fallback(
        &mut self,
        st: &mut State,
        code: Option<i64>,
        target: &str,
    ) -> Option<Value> {
        if !self.state.config_model
            && !self.state.model_fallback_tried
            && code == Some(-32601)
            && !target.is_empty()
        {
            self.state.config_model = true;
            self.state.model_fallback_tried = true;
            if self.state.model_config_id.is_empty() {
                self.state.model_config_id = "model".into();
            }
            return Some(set_model_with_dialect(st, self, target));
        }
        None
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        next_generic_effort(&mut self.state, st).into_iter().collect()
    }

    fn on_set_effort(&mut self, st: &mut State, effort: String) -> Option<Value> {
        if effort.is_empty() {
            self.state.effort = None;
            self.state.reset_effort = true;
        } else {
            self.state.effort = Some(effort);
            self.state.reset_effort = false;
        }
        next_generic_effort(&mut self.state, st)
    }

    fn on_set_effort_error(&mut self, _st: &mut State, em: &Emitter, msg: String) {
        handle_generic_effort_error(&mut self.state, em, msg);
    }

    fn on_set_effort_result(&mut self, _st: &mut State, _em: &Emitter, r: &Value) {
        self.state.effort_inflight = None;
        read_generic_effort(&mut self.state, r);
    }

    fn on_session_modes_reset(&mut self) {
        self.state.mode_config_id = None;
    }

    fn on_model_switch_pre_replace(&mut self, st: &mut State, em: &Emitter, m: &str, r: &Value) {
        if let Some((cid, _)) = config_model_option(r) {
            self.state.config_model = true;
            self.state.model_config_id = cid;
        }
        if read_generic_effort(&mut self.state, r) {
            let ret_model = config_model_option(r).and_then(|(_, cur)| cur);
            let target = ret_model.as_deref().unwrap_or(m);
            em.model_efforts(target, self.state.effort_levels.clone());
            if st.queued_model.is_none()
                && ret_model.as_deref().map_or(true, |ret| ret == m)
                && self
                    .state
                    .effort
                    .as_deref()
                    .is_some_and(|e| !self.state.effort_levels.iter().any(|l| l == e))
            {
                self.state.effort = None;
            }
        } else {
            self.state.clear_effort_options();
        }
    }

    fn on_config_option_update(&mut self, st: &mut State, em: &Emitter, u: &Value) {
        apply_generic_config_update(&mut self.state, st, em, u);
    }

    fn on_usage_update(&mut self, st: &State, u: &Value, _used: Option<f64>) {
        generic_usage_update(&mut self.state, st, u);
    }

    fn capture_pre_exit_stderr(&self, st: &State, killed: bool, fatal_present: bool) -> bool {
        !killed && !fatal_present && st.session_id.is_none()
    }

    fn format_exit_message(
        &self,
        st: &State,
        killed: bool,
        fatal_present: bool,
        pre_exit_stderr: &[String],
        env: &BTreeMap<String, String>,
        display_name: &str,
        mut msg: Option<String>,
    ) -> Option<String> {
        if let Some(m) = msg.as_mut() {
            *m = crate::acp_agents::scrub_secrets(m, env);
        }
        if !killed && !fatal_present && st.session_id.is_none() {
            let stdout_diag = format_startup_diagnostics(
                if msg.is_some() { &[] } else { pre_exit_stderr },
                &self.state.startup_stdout_tail,
                env,
            );
            if let Some(diag) = stdout_diag {
                msg = Some(match msg {
                    Some(m) => format!("{m}\n{diag}"),
                    None => format!("{display_name} exited before completing ACP handshake.\n{diag}"),
                });
            }
        }
        msg
    }

    fn format_auth_error(&self, _st: &State, spec: &StartSpec, msg: &str) -> String {
        format_auth_error(spec, &self.state.auth_methods, msg)
    }

    fn allow_auto_authenticate_on_error(&self, spec: &StartSpec) -> bool {
        spec.auth_method.is_some()
    }

    fn strict_http_mcp(&self) -> bool {
        false
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn on_init_result(&mut self, _st: &mut State, r: &Value, http_mcp_ok: bool) {
        self.state.http_mcp_ok = http_mcp_ok;
        self.state.can_load = r["agentCapabilities"]["loadSession"]
            .as_bool()
            .unwrap_or(false);
        self.state.auth_methods = r["authMethods"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                m["id"]
                    .as_str()
                    .or_else(|| m["name"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect();
    }

    fn on_session_ready_usage(&mut self, _st: &mut State, em: &Emitter, is_new: bool) {
        if is_new {
            self.state.seen_cost_usd = 0.0;
        } else {
            self.state.seen_cost_usd = self.state.seen_cost_usd.max(em.session_cost_usd());
        }
        self.state.turn_cost_usd = 0.0;
        self.state.turn_credits = 0.0;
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
        let mut models = super::parse_models(r);
        let mut config_current: Option<String> = None;
        if let Some((cid, cur)) = config_model_option(r) {
            self.state.config_model = true;
            self.state.model_config_id = cid;
            config_current = cur;
        }
        let has_config = read_generic_effort(&mut self.state, r);
        let mut active_model: Option<String> = None;
        if has_config {
            let cur_model = config_current
                .clone()
                .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
            if let Some(cur_id) = cur_model.as_deref() {
                if let Some(pos) = models.iter().position(|m| m.id == cur_id) {
                    models[pos].efforts = self.state.effort_levels.clone();
                    if is_new && pos > 0 {
                        let active = models.remove(pos);
                        models.insert(0, active);
                    }
                }
            }
            active_model = cur_model;
        }
        let current = config_current
            .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        let wanted = want.filter(|w| listed(w));
        if has_config {
            em.merge_models_with_cached_efforts(models, active_model.as_deref(), !is_new);
        } else {
            em.models(models);
        }
        st.model_current = current.clone();
        match (wanted, &current) {
            (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                out.push(set_model_with_dialect(st, self, &w))
            }
            (_, Some(c)) => {
                if has_config
                    && self
                        .state
                        .effort
                        .as_deref()
                        .is_some_and(|e| !self.state.effort_levels.iter().any(|l| l == e))
                {
                    self.state.effort = None;
                }
                em.model(c);
            }
            _ => {}
        }
    }

    fn on_session_modes_fallback(&mut self, st: &mut State, r: &Value) -> bool {
        if let Some((cid, plan, base)) = config_mode_option(r) {
            self.state.mode_config_id = Some(cid);
            st.plan_mode = plan;
            st.base_mode = base;
        }
        true
    }

    fn on_concurrent_prompt_done(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        if let Some(usage) = take_generic_prompt_usage(&mut self.state, r) {
            em.event(EventBody::Usage { usage });
        }
    }

    fn on_prompt_done_usage(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        em: &Emitter,
        r: &Value,
    ) {
        if let Some(usage) = take_generic_prompt_usage(&mut self.state, r) {
            em.event(EventBody::Usage { usage });
        }
    }
}
