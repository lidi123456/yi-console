//! Helpers for user-configured generic ACP agents (`ToolKind::Acp`).

use super::{is_auth_error, prompt_usage, Pending, State};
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

/// Extract `(actual_config_id, current_value)` for a model configOption (`category == "model"` first, then `id == "model"`).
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

/// Extract thinking effort option from `configOptions` (`category == "thought_level"` first, then common fallback IDs).
pub(crate) fn config_effort_option(v: &Value) -> Option<GenericEffortOption> {
    let opt = find_config_option(
        v,
        "thought_level",
        &["thought_level", "effort", "reasoning_effort"],
    )?;
    let config_id = opt["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("thought_level")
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

/// Extract `(actual_config_id, plan_mode_value, base_mode_value)` from `configOptions` (`category == "mode"` or `id == "mode"`).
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

pub(super) fn read_generic_effort(st: &mut State, v: &Value) -> bool {
    if !v["configOptions"].is_array() {
        return false;
    }
    if let Some(opt) = config_effort_option(v) {
        st.generic.effort_config_id = opt.config_id;
        st.generic.effort_levels = opt.levels;
        st.generic.effort_default = opt.default_value;
        st.generic.effort_current = opt.current;
    } else {
        st.generic.clear_effort_options();
    }
    true
}

pub(super) fn next_generic_effort(st: &mut State) -> Option<Value> {
    if !st.generic.enabled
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
    let config_id = if st.generic.effort_config_id.is_empty() {
        return None;
    } else {
        st.generic.effort_config_id.as_str()
    };
    let sid = st.session_id.clone()?;
    if let Some(want) = st.generic.effort.clone() {
        if !st.generic.effort_levels.iter().any(|l| l == &want) {
            return None;
        }
        if st.generic.effort_current.as_deref() == Some(want.as_str()) {
            return None;
        }
        let prev_raw = st.generic.effort_current.clone();
        st.generic.effort_current = Some(want.clone());
        st.generic.effort_inflight = Some((Some(want.clone()), prev_raw));
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": sid, "configId": config_id, "value": want}),
        ));
    }
    if st.generic.reset_effort {
        st.generic.reset_effort = false;
        let def = st.generic.effort_default.clone()?;
        if st.generic.effort_current.as_deref() == Some(def.as_str()) {
            return None;
        }
        let prev_raw = st.generic.effort_current.clone();
        st.generic.effort_current = Some(def.clone());
        st.generic.effort_inflight = Some((None, prev_raw));
        return Some(st.req(
            Pending::SetEffort,
            "session/set_config_option",
            json!({"sessionId": sid, "configId": config_id, "value": def}),
        ));
    }
    None
}

pub(super) fn apply_generic_config_update(st: &mut State, em: &Emitter, u: &Value) {
    if st.loading || st.session_id.is_none() {
        return;
    }
    let switching = st.switching.is_some() || st.queued_model.is_some();
    let model_opt = config_model_option(u);
    if let Some((cid, _)) = &model_opt {
        st.generic.config_model = true;
        st.generic.model_config_id = cid.clone();
    }
    // Publish effort options BEFORE `em.model` so switching to a model whose efforts were not yet
    // cached does not prematurely clear `info.effort`; skip while a model or effort switch is in flight.
    if !switching && st.generic.effort_inflight.is_none() && read_generic_effort(st, u) {
        if let Some(cur_model) = model_opt
            .as_ref()
            .and_then(|(_, cur)| cur.clone())
            .or_else(|| st.model_current.clone())
        {
            em.model_efforts(&cur_model, st.generic.effort_levels.clone());
        }
        if st
            .generic
            .effort
            .as_deref()
            .is_some_and(|e| !st.generic.effort_levels.iter().any(|l| l == e))
        {
            st.generic.effort = None;
        }
    }
    if let Some((_, Some(cur))) = &model_opt {
        if !switching {
            st.model_current = Some(cur.clone());
            em.model(cur);
        }
    }
    if let Some((cid, plan, base)) = config_mode_option(u) {
        st.generic.mode_config_id = Some(cid);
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

pub(super) fn handle_generic_effort_error(st: &mut State, em: &Emitter, msg: String) {
    let inflight = st.generic.effort_inflight.take();
    let (failed_target, prev_raw) = match inflight {
        Some((target, prev)) => (target, prev),
        None => (st.generic.effort.clone(), None),
    };
    let still_active = st.generic.effort == failed_target;
    if still_active {
        let restored = raw_to_hub_effort(prev_raw.as_deref(), st.generic.effort_default.as_deref());
        st.generic.effort = restored.clone();
        st.generic.effort_current = prev_raw;
        st.generic.reset_effort = false;
        em.effort_replaced(failed_target.as_deref(), restored.as_deref());
    }
    em.event(EventBody::error_coded(
        ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
        format!("Failed to set thinking level: {msg}"),
    ));
}

pub(super) fn generic_usage_update(st: &mut State, u: &Value) {
    let Some(amount) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) else {
        return;
    };
    let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
    if st.loading {
        if currency.eq_ignore_ascii_case("usd") {
            st.generic.seen_cost_usd = st.generic.seen_cost_usd.max(amount);
        }
        return;
    }
    if currency.eq_ignore_ascii_case("usd") {
        let delta = if amount >= st.generic.seen_cost_usd {
            amount - st.generic.seen_cost_usd
        } else {
            amount
        };
        st.generic.seen_cost_usd = amount;
        if delta > 0.0 {
            st.generic.turn_cost_usd += delta;
        }
    } else if currency.is_empty()
        || currency.eq_ignore_ascii_case("credit")
        || currency.eq_ignore_ascii_case("credits")
    {
        st.generic.turn_credits += amount;
    }
}

pub(super) fn take_generic_prompt_usage(st: &mut State, r: &Value) -> Option<Usage> {
    let cost_usd = std::mem::take(&mut st.generic.turn_cost_usd);
    let credits = std::mem::take(&mut st.generic.turn_credits);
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

/// Filter `spec.mcp_servers` for generic ACP servers according to `pass_mcp_servers` and `mcpCapabilities.http`.
pub(super) fn filter_mcp_servers(st: &mut State, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
    if !spec.acp_pass_mcp {
        return vec![];
    }
    if st.generic.http_mcp_ok {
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
    if !skipped_names.is_empty() && !st.generic.http_mcp_warned {
        st.generic.http_mcp_warned = true;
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

/// Format redacted stderr + non-JSON stdout tail for startup failures and timeouts.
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
        out.push_str("\nSign in with this agent's CLI on this machine first, or configure its environment variables");
    }
    if !auth_methods.is_empty() {
        out.push_str(&format!(" (auth methods: {})", auth_methods.join(", ")));
    }
    out
}
