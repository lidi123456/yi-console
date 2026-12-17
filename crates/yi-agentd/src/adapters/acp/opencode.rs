//! OpenCode-specific ACP helpers (`opencode acp`) and local SQLite database path resolution.

use super::{load_session, new_session, prompt_usage, resume_session, Pending, State, ToolState};
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::path::PathBuf;
use yi_proto::{ErrorDetail, EventBody, Usage};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OpencodeEffortOption {
    pub(crate) config_id: String,
    pub(crate) current: Option<String>,
    pub(crate) levels: Vec<String>,
    pub(crate) default_value: Option<String>,
}

#[derive(Default)]
pub(super) struct OpencodeState {
    pub(super) enabled: bool,
    /// OpenCode v2 exposes model selection via `configOptions` (`id: "model"`) and rejects
    /// legacy `session/set_model` with `-32601`; switch models via `session/set_config_option`.
    pub(super) config_model: bool,
    /// Thinking effort chosen in Yi Console (`None` = use OpenCode's default variant).
    pub(super) effort: Option<String>,
    /// Reset OpenCode's `effort` option back to its `"default"` sentinel once the session settles.
    pub(super) reset_effort: bool,
    /// ACP `configId` for OpenCode's effort option (usually `"effort"`).
    pub(super) effort_config_id: String,
    /// Non-default effort levels offered by OpenCode for the active model.
    pub(super) effort_levels: Vec<String>,
    /// Raw ACP `"default"` sentinel value offered by OpenCode for the active model, if any.
    pub(super) effort_default: Option<String>,
    /// Raw ACP `currentValue` of OpenCode's effort option (`Some("default")`, `Some("high")`, or `None`).
    pub(super) effort_current: Option<String>,
    /// In-flight `Pending::SetEffort`: `(target_hub_effort, prev_raw_current)`.
    pub(super) effort_inflight: Option<(Option<String>, Option<String>)>,
    /// Latest USD cost reported by `usage_update` (cumulative across the session in OpenCode v2).
    pub(super) seen_cost_usd: f64,
    /// Incremental USD cost accumulated during the active turn.
    pub(super) turn_cost_usd: f64,
}

impl OpencodeState {
    pub(super) fn clear_effort_options(&mut self) {
        self.effort_levels.clear();
        self.effort_default = None;
        self.effort_current = None;
    }
}

pub(super) fn opencode_raw_to_hub_effort(raw: Option<&str>, default_val: Option<&str>) -> Option<String> {
    let val = raw.filter(|s| !s.is_empty())?;
    if val.eq_ignore_ascii_case("default") || default_val.is_some_and(|d| d == val) {
        None
    } else {
        Some(val.to_string())
    }
}

pub(crate) fn opencode_config_model_id(v: &Value) -> Option<String> {
    v["configOptions"].as_array()?.iter().find_map(|o| {
        if o["id"].as_str() == Some("model") || o["category"].as_str() == Some("model") {
            o["currentValue"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        }
    })
}

pub(crate) fn opencode_effort_option(v: &Value) -> Option<OpencodeEffortOption> {
    let opt = v["configOptions"].as_array()?.iter().find(|o| {
        o["category"].as_str() == Some("thought_level") || o["id"].as_str() == Some("effort")
    })?;
    let config_id = opt["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("effort")
        .to_string();
    let current = opt["currentValue"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut levels = Vec::new();
    let mut default_value = None;
    for entry in opt["options"].as_array().into_iter().flatten() {
        let items: Vec<&Value> = if let Some(group) = entry["options"].as_array() {
            group.iter().collect()
        } else {
            vec![entry]
        };
        for item in items {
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
    }
    Some(OpencodeEffortOption {
        config_id,
        current,
        levels,
        default_value,
    })
}

pub(super) fn read_opencode_effort(oc: &mut OpencodeState, v: &Value) -> bool {
    if !v["configOptions"].is_array() {
        return false;
    }
    if let Some(opt) = opencode_effort_option(v) {
        oc.effort_config_id = opt.config_id;
        oc.effort_levels = opt.levels;
        oc.effort_default = opt.default_value;
        oc.effort_current = opt.current;
    } else {
        oc.effort_levels.clear();
        oc.effort_default = None;
        oc.effort_current = None;
    }
    true
}

pub(super) fn next_opencode_effort(oc: &mut OpencodeState, st: &mut State) -> Option<Value> {
    if !oc.enabled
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
    let config_id = if oc.effort_config_id.is_empty() {
        "effort"
    } else {
        oc.effort_config_id.as_str()
    };
    if let Some(want) = oc.effort.clone() {
        if oc.effort_current.as_deref() == Some(want.as_str())
            || !oc.effort_levels.iter().any(|l| l == &want)
        {
            return None;
        }
        let prev = oc.effort_current.clone();
        oc.effort_inflight = Some((Some(want.clone()), prev));
        oc.effort_current = Some(want.clone());
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": st.session_id, "configId": config_id, "value": want}),
        ));
    }
    if oc.reset_effort {
        oc.reset_effort = false;
        let def = oc.effort_default.clone()?;
        if oc.effort_current.as_deref() == Some(def.as_str()) {
            return None;
        }
        let prev = oc.effort_current.clone();
        oc.effort_inflight = Some((None, prev));
        oc.effort_current = Some(def.clone());
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": st.session_id, "configId": config_id, "value": def}),
        ));
    }
    None
}

pub(super) fn handle_opencode_effort_error(oc: &mut OpencodeState, em: &Emitter, msg: String) {
    let Some((failed_target, prev_raw)) = oc.effort_inflight.take() else {
        oc.effort = None;
        oc.reset_effort = false;
        oc.effort_current = None;
        em.event(EventBody::error_coded(
            ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
            format!("Failed to set thinking level: {msg}"),
        ));
        return;
    };
    oc.effort_current = prev_raw.clone();
    let still_matches = match (&failed_target, &oc.effort, oc.reset_effort) {
        (Some(t), Some(cur), false) => t == cur,
        (None, None, _) => true,
        _ => false,
    };
    if !still_matches {
        return;
    }
    let actual_hub = opencode_raw_to_hub_effort(prev_raw.as_deref(), oc.effort_default.as_deref());
    oc.effort = actual_hub.clone();
    oc.reset_effort = false;
    em.effort_replaced(failed_target.as_deref(), actual_hub.as_deref());
    em.event(EventBody::error_coded(
        ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
        format!("Failed to set thinking level: {msg}"),
    ));
}

pub(super) fn opencode_config_modes(r: &Value) -> (Option<String>, Option<String>) {
    let Some(opt) = r["configOptions"].as_array().and_then(|arr| {
        arr.iter()
            .find(|o| o["id"].as_str() == Some("mode") || o["category"].as_str() == Some("mode"))
    }) else {
        return (None, None);
    };
    let values: Vec<&str> = opt["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["value"].as_str())
        .collect();
    let plan = values
        .iter()
        .copied()
        .find(|id| id.contains("plan"))
        .map(str::to_string);
    let current = opt["currentValue"].as_str();
    let base = current
        .filter(|id| !id.contains("plan"))
        .or_else(|| values.iter().copied().find(|id| !id.contains("plan")))
        .map(str::to_string);
    (plan, base)
}

pub(super) fn apply_opencode_config_update(
    oc: &mut OpencodeState,
    st: &mut State,
    em: &Emitter,
    u: &Value,
) {
    if st.loading || st.session_id.is_none() {
        return;
    }
    let Some(arr) = u["configOptions"].as_array() else {
        return;
    };
    let switching = st.switching.is_some() || st.queued_model.is_some();
    let has_config = if !switching && oc.effort_inflight.is_none() {
        read_opencode_effort(oc, u)
    } else {
        false
    };
    let active_model = opencode_config_model_id(u).or_else(|| st.model_current.clone());
    if has_config && !switching {
        if let Some(model) = active_model.as_deref() {
            em.model_efforts(model, oc.effort_levels.clone());
        }
        if oc
            .effort
            .as_deref()
            .is_some_and(|e| !oc.effort_levels.iter().any(|l| l == e))
        {
            oc.effort = None;
        }
    }
    for opt in arr {
        let id = opt["id"].as_str().unwrap_or("");
        let cat = opt["category"].as_str().unwrap_or("");
        let Some(cur) = opt["currentValue"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if id == "model" || cat == "model" {
            if !switching && st.model_current.as_deref() != Some(cur) {
                st.model_current = Some(cur.to_string());
                em.model(cur);
            }
        } else if id == "mode" || cat == "mode" {
            let plan = cur.contains("plan");
            if plan != (st.perm == "plan") {
                st.perm = if plan { "plan".into() } else { "default".into() };
                em.permission_mode(&st.perm);
            }
        }
    }
}

pub(super) fn opencode_usage_update(oc: &mut OpencodeState, st: &State, u: &Value) {
    let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
    if !currency.eq_ignore_ascii_case("USD") {
        return;
    }
    let Some(amount) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) else {
        return;
    };
    if st.loading {
        oc.seen_cost_usd = oc.seen_cost_usd.max(amount);
        return;
    }
    if amount > oc.seen_cost_usd {
        oc.turn_cost_usd += amount - oc.seen_cost_usd;
        oc.seen_cost_usd = amount;
    }
}

pub(super) fn read_opencode_session_cost(db_path: &std::path::Path, session_id: &str) -> Option<f64> {
    use rusqlite::{Connection, OpenFlags};
    if session_id.is_empty() || !db_path.is_file() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(std::time::Duration::from_millis(500));
    let has_table = |name: &str| -> bool {
        con.query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            [name],
            |_| Ok(true),
        )
        .unwrap_or(false)
    };
    if has_table("session_v2") {
        if let Ok(cost) = con.query_row(
            "SELECT cost FROM session_v2 WHERE id = ?1 LIMIT 1",
            [session_id],
            |r| r.get::<_, f64>(0),
        ) {
            if cost > 0.0 {
                return Some(cost);
            }
        }
        if has_table("session_message") {
            let mut sum = 0.0f64;
            if let Ok(mut stmt) = con.prepare(
                "SELECT data FROM session_message WHERE session_id = ?1 AND type = 'assistant'",
            ) {
                if let Ok(rows) = stmt.query_map([session_id], |r| r.get::<_, String>(0)) {
                    for raw in rows.flatten() {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                            if let Some(c) = v["cost"].as_f64().filter(|c| *c > 0.0) {
                                sum += c;
                            }
                        }
                    }
                }
            }
            if sum > 0.0 {
                return Some(sum);
            }
        }
    } else if has_table("message") {
        let mut sum = 0.0f64;
        if let Ok(mut stmt) = con.prepare("SELECT data FROM message WHERE session_id = ?1") {
            if let Ok(rows) = stmt.query_map([session_id], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        if let Some(c) = v["cost"].as_f64().filter(|c| *c > 0.0) {
                            sum += c;
                        }
                    }
                }
            }
        }
        if sum > 0.0 {
            return Some(sum);
        }
    }
    None
}

pub(super) fn seed_opencode_usage_from_db(
    oc: &mut OpencodeState,
    st: &State,
    db_path: &std::path::Path,
) {
    oc.turn_cost_usd = 0.0;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    if let Some(cost) = read_opencode_session_cost(db_path, sid) {
        oc.seen_cost_usd = oc.seen_cost_usd.max(cost);
    }
}

pub(super) fn seed_opencode_usage(oc: &mut OpencodeState, st: &State) {
    oc.turn_cost_usd = 0.0;
    let Some(db) = opencode_db_path() else {
        return;
    };
    seed_opencode_usage_from_db(oc, st, &db);
}

pub(super) fn take_opencode_prompt_usage(oc: &mut OpencodeState, r: &Value) -> Option<Usage> {
    let cost = std::mem::take(&mut oc.turn_cost_usd);
    let mut usage = prompt_usage(&r["usage"]).unwrap_or_default();
    if cost > 0.0 {
        usage.cost_usd = cost;
    }
    (usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        > 0
        || usage.cost_usd > 0.0)
        .then_some(usage)
}

pub(super) fn opencode_exit_suffix(u: &Value) -> Option<String> {
    let code = u["rawOutput"]["metadata"]["exit"].as_i64()?;
    (code != 0).then(|| format!("exit code: {code}"))
}

pub fn opencode_db_candidates_with_home(
    host_home: &std::path::Path,
    opencode_db_env: Option<&str>,
    xdg_data_home: Option<&str>,
    local_app_data: Option<&str>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = opencode_db_env.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(p));
    }
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(xdg).join("opencode").join("opencode.db"));
    }
    out.push(
        host_home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("opencode.db"),
    );
    if cfg!(target_os = "macos") {
        out.push(
            host_home
                .join("Library")
                .join("Application Support")
                .join("opencode")
                .join("opencode.db"),
        );
    }
    if let Some(local) = local_app_data.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(PathBuf::from(local).join("opencode").join("opencode.db"));
    }
    out
}

pub fn opencode_db_path() -> Option<PathBuf> {
    let home = crate::paths::home();
    let db_env = std::env::var("OPENCODE_DB").ok();
    let xdg = std::env::var("XDG_DATA_HOME").ok();
    let local = std::env::var("LOCALAPPDATA").ok();
    opencode_db_candidates_with_home(
        &home,
        db_env.as_deref(),
        xdg.as_deref(),
        local.as_deref(),
    )
    .into_iter()
    .find(|p| p.is_file())
}

/// OpenCode (`opencode acp`) ACP dialect owning all OpenCode-specific state.
pub struct OpencodeDialect {
    pub(super) state: OpencodeState,
}

impl Default for OpencodeDialect {
    fn default() -> Self {
        Self::new()
    }
}

impl OpencodeDialect {
    pub fn new() -> Self {
        Self {
            state: OpencodeState {
                enabled: true,
                ..Default::default()
            },
        }
    }
}

impl super::dialect::AcpDialect for OpencodeDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn launch_env(
        &self,
        spec: &crate::adapters::StartSpec,
        env: &mut std::collections::BTreeMap<String, String>,
    ) {
        if spec.permission_mode == "bypass" {
            env.entry("OPENCODE_PERMISSION".into())
                .or_insert_with(|| r#"{"*":"allow"}"#.into());
        }
    }

    fn display_name<'a>(&self, _spec: &'a crate::adapters::StartSpec) -> &'a str {
        "opencode"
    }

    fn init_state(&mut self, _st: &mut State, spec: &crate::adapters::StartSpec) {
        self.state.enabled = true;
        self.state.effort = spec.effort.clone().filter(|e| !e.is_empty());
        self.state.reset_effort =
            spec.resume.is_some() && spec.effort.as_deref().map_or(true, str::is_empty);
    }

    fn open_session_request(
        &mut self,
        st: &mut State,
        spec: &crate::adapters::StartSpec,
        _em: &Emitter,
    ) -> Value {
        let mcp = spec.mcp_servers.clone();
        match &spec.resume {
            Some(sid) if !spec.replay && st.can_resume => resume_session(st, spec, mcp, sid),
            Some(sid) => load_session(st, spec, mcp, sid),
            None => new_session(st, spec, mcp),
        }
    }

    fn build_model_set(&self, st: &mut State, sid: &str, model: &str) -> Value {
        if self.state.config_model {
            st.req(
                Pending::SetModel,
                "session/set_config_option",
                json!({"sessionId": sid, "configId": "model", "value": model}),
            )
        } else {
            st.req(
                Pending::SetModel,
                "session/set_model",
                json!({"sessionId": sid, "modelId": model}),
            )
        }
    }

    fn drain_outbound(&mut self, st: &mut State) -> Vec<Value> {
        next_opencode_effort(&mut self.state, st).into_iter().collect()
    }

    fn on_set_effort(&mut self, st: &mut State, effort: String) -> Option<Value> {
        if effort.is_empty() {
            self.state.effort = None;
            self.state.reset_effort = true;
        } else {
            self.state.effort = Some(effort);
            self.state.reset_effort = false;
        }
        next_opencode_effort(&mut self.state, st)
    }

    fn on_set_effort_error(&mut self, _st: &mut State, em: &Emitter, msg: String) {
        handle_opencode_effort_error(&mut self.state, em, msg);
    }

    fn on_set_effort_result(&mut self, _st: &mut State, _em: &Emitter, r: &Value) {
        self.state.effort_inflight = None;
        read_opencode_effort(&mut self.state, r);
    }

    fn on_model_switch_pre_replace(&mut self, st: &mut State, em: &Emitter, m: &str, r: &Value) {
        if read_opencode_effort(&mut self.state, r) {
            let ret_model = opencode_config_model_id(r);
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
        apply_opencode_config_update(&mut self.state, st, em, u);
    }

    fn on_usage_update(&mut self, st: &State, u: &Value, _used: Option<f64>) {
        opencode_usage_update(&mut self.state, st, u);
    }

    fn on_tool_call_done(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _id: &str,
        _status: &str,
        _command_text: bool,
        u: &Value,
        _t: &ToolState,
        output: &mut String,
        is_error: &mut bool,
    ) -> bool {
        if let Some(suffix) = opencode_exit_suffix(u) {
            *is_error = true;
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&suffix);
        }
        false
    }

    fn login_command(&self) -> &'static str {
        "opencode auth login"
    }

    fn allow_implicit_auth_method(&self) -> bool {
        false
    }

    fn on_session_ready_usage(&mut self, st: &mut State, _em: &Emitter, is_new: bool) {
        if is_new {
            self.state.seen_cost_usd = 0.0;
            self.state.turn_cost_usd = 0.0;
        } else {
            seed_opencode_usage(&mut self.state, st);
        }
    }

    fn on_session_models(
        &mut self,
        st: &mut State,
        spec: &crate::adapters::StartSpec,
        em: &Emitter,
        r: &Value,
        is_new: bool,
        out: &mut Vec<Value>,
    ) {
        let mut models = super::parse_models(r);
        let has_legacy_models = r["models"]["availableModels"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
        let has_config_model = r["configOptions"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|o| o["id"].as_str() == Some("model") || o["category"].as_str() == Some("model"))
        });
        self.state.config_model = has_config_model && !has_legacy_models;
        let has_config = read_opencode_effort(&mut self.state, r);
        let mut active_model: Option<String> = None;
        if has_config {
            if let Some(cur_model) = opencode_config_model_id(r) {
                if let Some(pos) = models.iter().position(|m| m.id == cur_model) {
                    models[pos].efforts = self.state.effort_levels.clone();
                    if is_new && pos > 0 {
                        let active = models.remove(pos);
                        models.insert(0, active);
                    }
                }
                active_model = Some(cur_model);
            }
        }
        let current = opencode_config_model_id(r)
            .or_else(|| r["models"]["currentModelId"].as_str().map(str::to_string));
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        let wanted = want.filter(|w| listed(w));
        em.merge_models_with_cached_efforts(models, active_model.as_deref(), !is_new);
        st.model_current = current.clone();
        match (wanted, &current) {
            (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                out.push(super::set_model_with_dialect(st, self, &w))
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
        let (plan, base) = opencode_config_modes(r);
        st.plan_mode = plan;
        st.base_mode = base;
        true
    }

    fn on_concurrent_prompt_done(&mut self, _st: &mut State, em: &Emitter, r: &Value) {
        if let Some(usage) = take_opencode_prompt_usage(&mut self.state, r) {
            em.event(EventBody::Usage { usage });
        }
    }

    fn on_prompt_done_usage(
        &mut self,
        _st: &mut State,
        _spec: &crate::adapters::StartSpec,
        em: &Emitter,
        r: &Value,
    ) {
        if let Some(usage) = take_opencode_prompt_usage(&mut self.state, r) {
            em.event(EventBody::Usage { usage });
        }
    }
}
