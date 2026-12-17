//! Reusable ACP `configOptions` thought-level / effort state machine and probe dialect
//! shared by ACP-based built-in agents that expose model reasoning efforts via ACP `configOptions`.

use crate::adapters::acp::generic::{config_effort_option, config_model_option};
use crate::adapters::acp::{parse_models, AcpDialect, Pending, State};
use crate::adapters::StartSpec;
use crate::hub::Emitter;
use crate::probe::{AcpProbeDialect, AcpProbeStep, Probe};
use serde_json::{json, Value};
use std::collections::HashSet;
use yi_proto::{ErrorDetail, EventBody, ModelOption};

fn raw_to_hub_effort(raw: Option<&str>, default_val: Option<&str>) -> Option<String> {
    let val = raw.filter(|s| !s.is_empty())?;
    if val.eq_ignore_ascii_case("default") || default_val.is_some_and(|d| d == val) {
        None
    } else {
        Some(val.to_string())
    }
}

fn current_model_id_from(v: &Value) -> Option<String> {
    config_model_option(v)
        .and_then(|(_, cur)| cur)
        .or_else(|| v["models"]["currentModelId"].as_str().map(str::to_string))
}

fn pick_default_effort(
    default_val: Option<&str>,
    current_val: Option<&str>,
    levels: &[String],
) -> String {
    if let Some(d) = default_val.filter(|d| !d.is_empty() && levels.iter().any(|l| l == d)) {
        return d.to_string();
    }
    if let Some(c) = current_val.filter(|c| !c.is_empty() && levels.iter().any(|l| l == c)) {
        return c.to_string();
    }
    String::new()
}

/// Reusable state machine tracking ACP `thought_level` / `effort` / `reasoning_effort`
/// `configOptions`, coordinating cleanly with `Pending::SetModel` / `Pending::SetEffort` /
/// `Pending::SetConfig`, empty-string default reset, model-switch effort updates, server
/// clamping backoff, and error rollback.
#[derive(Default)]
pub(crate) struct AcpEffortTracker {
    pub(crate) effort: Option<String>,
    pub(crate) reset_effort: bool,
    pub(crate) config_id: String,
    pub(crate) levels: Vec<String>,
    pub(crate) default_value: Option<String>,
    /// Initial `currentValue` reported when options first loaded for the active model;
    /// used as fallback reset target when `options` omits a literal `"default"` entry.
    pub(crate) initial_default: Option<String>,
    pub(crate) current: Option<String>,
    pub(crate) options_loaded: bool,
    /// In-flight `Pending::SetEffort`: `(target_hub_effort, requested_raw, prev_raw_current)`.
    pub(crate) inflight: Option<(Option<String>, String, Option<String>)>,
    /// Target value rejected/clamped by server so `next_outbound` never enters a retry loop.
    pub(crate) clamped_target: Option<String>,
    /// Optional fallback config id when `configOptions` omits an id on initial setup.
    pub(crate) fallback_config_id: &'static str,
}

impl AcpEffortTracker {
    pub(crate) fn new(fallback_config_id: &'static str) -> Self {
        Self {
            fallback_config_id,
            ..Default::default()
        }
    }

    pub(crate) fn init(&mut self, spec: &StartSpec) {
        self.effort = spec.effort.clone().filter(|e| !e.is_empty());
        self.reset_effort =
            spec.resume.is_some() && spec.effort.as_deref().map_or(true, str::is_empty);
        self.clear_options();
        self.inflight = None;
    }

    pub(crate) fn clear_options(&mut self) {
        self.config_id.clear();
        self.levels.clear();
        self.default_value = None;
        self.initial_default = None;
        self.current = None;
        self.options_loaded = false;
        self.clamped_target = None;
    }

    fn effective_default(&self) -> Option<&str> {
        self.default_value
            .as_deref()
            .or(self.initial_default.as_deref())
    }

    pub(crate) fn read_from(&mut self, v: &Value) -> bool {
        if !v["configOptions"].is_array() {
            return false;
        }
        if let Some(opt) = config_effort_option(v) {
            if !self.options_loaded {
                self.initial_default = opt
                    .default_value
                    .clone()
                    .or_else(|| opt.current.clone())
                    .filter(|s| !s.is_empty());
            }
            self.config_id = opt.config_id;
            self.levels = opt.levels;
            self.default_value = opt.default_value;
            self.current = opt.current;
            self.options_loaded = true;
        } else {
            self.clear_options();
            self.options_loaded = true;
        }
        true
    }

    pub(crate) fn on_session_models(
        &mut self,
        dialect: &dyn AcpDialect,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
        is_new: bool,
        out: &mut Vec<Value>,
    ) {
        let mut models = parse_models(r);
        let current = current_model_id_from(r);
        let has_config = self.read_from(r);
        if has_config {
            if let Some(cur_id) = current.as_deref() {
                if let Some(pos) = models.iter().position(|m| m.id == cur_id) {
                    models[pos].efforts = self.levels.clone();
                    if is_new && models[pos].default_effort.is_empty() {
                        models[pos].default_effort = pick_default_effort(
                            self.default_value.as_deref(),
                            self.current.as_deref(),
                            &self.levels,
                        );
                    }
                    if is_new && pos > 0 {
                        let active = models.remove(pos);
                        models.insert(0, active);
                    }
                }
            }
        }
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        let wanted = want.filter(|w| listed(w));
        // Only treat `current` as authoritative when `configOptions` was actually reported,
        // preventing responses without `configOptions` from wiping cached model efforts.
        let active_arg = has_config.then_some(current.as_deref()).flatten();
        em.merge_models_with_cached_efforts(models, active_arg, !is_new);
        st.model_current = current.clone();
        match (wanted, &current) {
            (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                let sid = st.session_id.clone().unwrap_or_default();
                st.switching = Some(w.clone());
                self.clear_options();
                out.push(dialect.build_model_set(st, &sid, &w));
            }
            (_, Some(c)) => {
                if has_config
                    && self
                        .effort
                        .as_deref()
                        .is_some_and(|e| !self.levels.iter().any(|l| l == e))
                {
                    self.effort = None;
                }
                em.model(c);
            }
            _ => {}
        }
        if let Some(req) = self.next_outbound(st) {
            out.push(req);
        }
    }

    pub(crate) fn on_model_switch_pre_replace(
        &mut self,
        st: &mut State,
        em: &Emitter,
        m: &str,
        r: &Value,
    ) {
        if r["configOptions"].is_array() {
            // Reset per-model option state before loading the new model's options so the
            // previous model's initial_default / clamped_target never leak onto the new model.
            self.options_loaded = false;
            self.initial_default = None;
            self.clamped_target = None;
        }
        if self.read_from(r) {
            let ret_model = config_model_option(r).and_then(|(_, cur)| cur);
            let target = ret_model.as_deref().unwrap_or(m);
            em.model_efforts(target, self.levels.clone());
            if st.queued_model.is_none()
                && ret_model.as_deref().map_or(true, |ret| ret == m)
                && self
                    .effort
                    .as_deref()
                    .is_some_and(|e| !self.levels.iter().any(|l| l == e))
            {
                self.effort = None;
            }
        } else {
            self.clear_options();
        }
    }

    pub(crate) fn on_config_option_update(
        &mut self,
        st: &mut State,
        em: &Emitter,
        u: &Value,
    ) {
        if st.loading || st.session_id.is_none() {
            return;
        }
        let switching = st.switching.is_some() || st.queued_model.is_some();
        let model_opt = config_model_option(u);
        let model_changed = model_opt
            .as_ref()
            .and_then(|(_, cur)| cur.as_deref())
            .is_some_and(|cur| st.model_current.as_deref() != Some(cur));
        if !switching && self.inflight.is_none() {
            if model_changed && u["configOptions"].is_array() {
                self.options_loaded = false;
                self.initial_default = None;
                self.clamped_target = None;
            }
            if self.read_from(u) {
                if let Some(cur_model) = model_opt
                    .as_ref()
                    .and_then(|(_, cur)| cur.clone())
                    .or_else(|| st.model_current.clone())
                {
                    em.model_efforts(&cur_model, self.levels.clone());
                }
                if self
                    .effort
                    .as_deref()
                    .is_some_and(|e| !self.levels.iter().any(|l| l == e))
                {
                    self.effort = None;
                }
            }
        }
        if let Some((_, Some(cur))) = &model_opt {
            if !switching {
                st.model_current = Some(cur.clone());
                em.model(cur);
            }
        }
    }

    pub(crate) fn on_set_effort(&mut self, st: &mut State, effort: String) -> Option<Value> {
        self.clamped_target = None;
        if effort.is_empty() {
            self.effort = None;
            self.reset_effort = true;
        } else {
            self.effort = Some(effort);
            self.reset_effort = false;
        }
        self.next_outbound(st)
    }

    pub(crate) fn on_set_effort_result(&mut self, em: &Emitter, r: &Value) {
        self.apply_set_effort_result(Some(em), r);
    }

    fn apply_set_effort_result(&mut self, em: Option<&Emitter>, r: &Value) {
        let inflight = self.inflight.take();
        let had_cfg = self.read_from(r);
        if had_cfg {
            if let Some((target_hub, requested_raw, _)) = inflight {
                if self.current.as_deref() != Some(requested_raw.as_str()) {
                    // Server clamped or ignored the requested value: stop retrying this target,
                    // adopt the server's reported effort state if no newer pick arrived, and
                    // sync Hub/UI via `em.effort_replaced`.
                    self.clamped_target = Some(requested_raw);
                    if self.effort == target_hub {
                        let accepted =
                            raw_to_hub_effort(self.current.as_deref(), self.effective_default());
                        self.effort = accepted.clone();
                        self.reset_effort = false;
                        if let Some(em) = em {
                            em.effort_replaced(target_hub.as_deref(), accepted.as_deref());
                        }
                    }
                } else {
                    self.clamped_target = None;
                }
            }
        }
    }

    pub(crate) fn on_set_effort_error(&mut self, em: &Emitter, msg: String) {
        let inflight = self.inflight.take();
        let (failed_target, prev_raw) = match inflight {
            Some((target, _, prev)) => (target, prev),
            None => (self.effort.clone(), None),
        };
        // Unconditionally restore `self.current` to the server's pre-request state even if a
        // newer `SetEffort` already overwrote `self.effort`, so the next sync sees true state.
        self.current = prev_raw.clone();
        if self.effort == failed_target {
            let restored = raw_to_hub_effort(prev_raw.as_deref(), self.effective_default());
            self.effort = restored.clone();
            self.reset_effort = false;
            em.effort_replaced(failed_target.as_deref(), restored.as_deref());
        }
        em.event(EventBody::error_coded(
            ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
            format!("Failed to set thinking level: {msg}"),
        ));
    }

    pub(crate) fn next_outbound(&mut self, st: &mut State) -> Option<Value> {
        if st.loading
            || st.session_id.is_none()
            || st.switching.is_some()
            || !self.options_loaded
            || st
                .pending
                .values()
                .any(|p| matches!(p, Pending::SetModel | Pending::SetEffort | Pending::SetConfig))
        {
            return None;
        }
        let config_id = if !self.config_id.is_empty() {
            self.config_id.as_str()
        } else if !self.fallback_config_id.is_empty() && !self.levels.is_empty() {
            self.fallback_config_id
        } else {
            // Options have loaded for this model and it exposes no effort config; clear reset flag.
            self.reset_effort = false;
            return None;
        };
        let sid = st.session_id.clone()?;
        if let Some(want) = self.effort.clone() {
            if !self.levels.iter().any(|l| l == &want) {
                return None;
            }
            if self.current.as_deref() == Some(want.as_str())
                || self.clamped_target.as_deref() == Some(want.as_str())
            {
                return None;
            }
            let prev_raw = self.current.clone();
            self.current = Some(want.clone());
            self.inflight = Some((Some(want.clone()), want.clone(), prev_raw));
            return Some(st.req(
                Pending::SetEffort,
                "session/set_config_option",
                json!({"sessionId": sid, "configId": config_id, "value": want}),
            ));
        }
        if self.reset_effort {
            self.reset_effort = false;
            let def = self.effective_default()?.to_string();
            if self.current.as_deref() == Some(def.as_str())
                || self.clamped_target.as_deref() == Some(def.as_str())
            {
                return None;
            }
            let prev_raw = self.current.clone();
            self.current = Some(def.clone());
            self.inflight = Some((None, def.clone(), prev_raw));
            return Some(st.req(
                Pending::SetEffort,
                "session/set_config_option",
                json!({"sessionId": sid, "configId": config_id, "value": def}),
            ));
        }
        None
    }
}

/// ACP probe dialect that populates `ModelOption.efforts` + `default_effort` from `session/new`'s
/// `configOptions`, marks only the probed active model in `authoritative_efforts` so unswept
/// models keep cached efforts, propagates `session/new` errors, and optionally deletes the
/// temporary probe session.
pub(crate) struct EffortAcpProbe {
    pub(crate) delete_method: Option<&'static str>,
}

impl AcpProbeDialect for EffortAcpProbe {
    fn record_session_new_error(&self) -> bool {
        true
    }

    fn parse_models(&mut self, result: &Value) -> Vec<ModelOption> {
        let mut models = parse_models(result);
        if let Some(opt) = config_effort_option(result) {
            if !opt.levels.is_empty() {
                if let Some(cid) = current_model_id_from(result) {
                    if let Some(pos) = models.iter().position(|m| m.id == cid) {
                        models[pos].default_effort = pick_default_effort(
                            opt.default_value.as_deref(),
                            opt.current.as_deref(),
                            &opt.levels,
                        );
                        models[pos].efforts = opt.levels;
                        if pos > 0 {
                            let active = models.remove(pos);
                            models.insert(0, active);
                        }
                    }
                }
            }
        }
        models
    }

    fn on_session_ready(&mut self, _sid: &str, result: &Value, out: &mut Probe) -> AcpProbeStep {
        // Only the active session model's efforts were observed during this single-session probe;
        // set `authoritative_efforts` so unswept models keep their cached efforts on merge.
        let mut inspected = HashSet::new();
        if result["configOptions"].is_array() {
            if let Some(cid) = current_model_id_from(result) {
                inspected.insert(cid);
            }
        }
        out.authoritative_efforts = Some(inspected);
        AcpProbeStep::Finish
    }

    fn delete_session_method(&self) -> Option<&'static str> {
        self.delete_method
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_tracker_preserves_reset_until_loaded_handles_initial_default_and_clamping() {
        let mut tr = AcpEffortTracker::new("reasoning_effort");
        let mut st = State::default();
        st.session_id = Some("s1".into());
        // Reset requested before options are loaded must NOT be discarded early.
        assert!(tr.on_set_effort(&mut st, String::new()).is_none());
        assert!(tr.reset_effort);

        // Load options with no literal "default" (levels = low/medium/high, initial current = medium).
        let cfg = json!({
            "configOptions": [{
                "id": "reasoning_effort",
                "category": "thought_level",
                "currentValue": "medium",
                "options": [
                    {"value": "low", "name": "Low"},
                    {"value": "medium", "name": "Medium"},
                    {"value": "high", "name": "High"}
                ]
            }]
        });
        assert!(tr.read_from(&cfg));
        assert_eq!(tr.initial_default.as_deref(), Some("medium"));

        // Switch to high, then clear back to default -> resets to initial_default ("medium").
        let req1 = tr.on_set_effort(&mut st, "high".into()).unwrap();
        assert_eq!(req1["params"]["value"], "high");
        st.pending.clear();
        tr.apply_set_effort_result(
            None,
            &json!({
                "configOptions": [{
                    "id": "reasoning_effort",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [{"value": "low"}, {"value": "medium"}, {"value": "high"}]
                }]
            }),
        );
        let req2 = tr.on_set_effort(&mut st, String::new()).unwrap();
        assert_eq!(req2["params"]["value"], "medium");
        st.pending.clear();

        // Server clamps "high" -> "medium": must stop retrying "high".
        let req3 = tr.on_set_effort(&mut st, "high".into()).unwrap();
        assert_eq!(req3["params"]["value"], "high");
        st.pending.clear();
        tr.apply_set_effort_result(None, &cfg);
        assert!(tr.next_outbound(&mut st).is_none());
    }

    #[test]
    fn effort_probe_records_session_new_error_and_partial_authoritative_efforts() {
        let mut probe = EffortAcpProbe {
            delete_method: None,
        };
        assert!(probe.record_session_new_error());
        let res = json!({
            "models": {
                "currentModelId": "m2",
                "availableModels": [
                    {"modelId": "m1", "name": "M1"},
                    {"modelId": "m2", "name": "M2"}
                ]
            },
            "configOptions": [{
                "id": "thought_level",
                "category": "thought_level",
                "currentValue": "medium",
                "options": [{"value": "low"}, {"value": "medium"}, {"value": "high"}]
            }]
        });
        let mut out = Probe {
            models: probe.parse_models(&res),
            ..Default::default()
        };
        assert_eq!(out.models[0].id, "m2");
        assert_eq!(out.models[0].default_effort, "medium");
        assert_eq!(out.models[0].efforts, vec!["low", "medium", "high"]);
        let _ = probe.on_session_ready("s1", &res, &mut out);
        let auth = out.authoritative_efforts.unwrap();
        assert!(auth.contains("m2"));
        assert!(!auth.contains("m1"));
    }
}
