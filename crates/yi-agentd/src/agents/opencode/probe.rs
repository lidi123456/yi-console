//! OpenCode ACP model + per-model effort sweep probe and Console/Go + ChatGPT Wham quota probe.

use crate::adapters;
use crate::adapters::acp::AcpDialect;
use crate::agents::common::chatgpt_wham::{fetch_chatgpt_wham_usage, UsageSlice};
use crate::probe::{
    err_detail, json_epoch_ms, label_params_map, round_pct, run_acp_probe, tool_not_found_err,
    AcpProbeDialect, AcpProbeStep, Probe, ProbeEnv, QuotaInfo, QuotaWindow, MODELS_TIMEOUT,
};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};
use yi_proto::*;

/// Wall-clock budget for OpenCode's sequential per-model `session/set_config_option` effort sweep
/// inside `AcpProbe`, leaving ample headroom before `MODELS_TIMEOUT` (90 s) for `session/delete`.
const OPENCODE_EFFORT_SWEEP_BUDGET: Duration = Duration::from_secs(25);

pub(crate) struct OpencodeAcpProbe {
    pub(crate) sweep: VecDeque<String>,
    inflight: Option<(u64, String)>,
    next_id: u64,
    pub(crate) deadline: Option<Instant>,
}

impl OpencodeAcpProbe {
    pub(crate) fn new() -> Self {
        Self {
            sweep: VecDeque::new(),
            inflight: None,
            next_id: 100,
            deadline: None,
        }
    }

    fn mark_inspected(out: &mut Probe, model_id: &str) {
        out.authoritative_efforts
            .get_or_insert_with(HashSet::new)
            .insert(model_id.to_string());
    }

    fn send_next_model(&mut self, sid: &str) -> AcpProbeStep {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.sweep.clear();
            return AcpProbeStep::Finish;
        }
        let Some(model) = self.sweep.pop_front() else {
            return AcpProbeStep::Finish;
        };
        let req_id = self.next_id;
        self.next_id += 1;
        self.inflight = Some((req_id, model.clone()));
        AcpProbeStep::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/set_config_option",
            "params": {"sessionId": sid, "configId": "model", "value": model}
        })])
    }
}

impl AcpProbeDialect for OpencodeAcpProbe {
    fn on_session_ready(&mut self, sid: &str, r: &Value, out: &mut Probe) -> AcpProbeStep {
        // Track exactly which OpenCode models had their effort options observed in this probe.
        out.authoritative_efforts = Some(HashSet::new());
        let has_config_model = r["configOptions"].as_array().is_some_and(|arr| {
            arr.iter().any(|o| {
                o["id"].as_str() == Some("model") || o["category"].as_str() == Some("model")
            })
        });
        if has_config_model {
            let current = adapters::acp::opencode_config_model_id(r);
            if let Some(cur_id) = current.as_deref() {
                // Promote OpenCode's default/active model to index 0 so "Tool Default"
                // in the new-session picker inherits its exact effort levels.
                if let Some(pos) = out.models.iter().position(|m| m.id == cur_id) {
                    if pos > 0 {
                        let active = out.models.remove(pos);
                        out.models.insert(0, active);
                    }
                    if let Some(eff) = adapters::acp::opencode_effort_option(r) {
                        out.models[0].efforts = eff.levels;
                    }
                    Self::mark_inspected(out, cur_id);
                }
            }
            if !sid.is_empty() && out.models.len() > 1 {
                self.sweep = out
                    .models
                    .iter()
                    .filter(|m| current.as_deref() != Some(m.id.as_str()))
                    .map(|m| m.id.clone())
                    .collect();
                self.deadline = Some(Instant::now() + OPENCODE_EFFORT_SWEEP_BUDGET);
                return self.send_next_model(sid);
            }
        }
        AcpProbeStep::Finish
    }

    fn on_custom_response(
        &mut self,
        id: u64,
        sid: &str,
        msg: &Value,
        out: &mut Probe,
        _error: &mut Option<String>,
    ) -> AcpProbeStep {
        if !self.inflight.as_ref().is_some_and(|(rid, _)| *rid == id) {
            return AcpProbeStep::Wait;
        }
        let (_, target_model) = self.inflight.take().unwrap();
        if let Some(err) = msg.get("error") {
            if err["code"].as_i64() == Some(-32601) {
                // Older OpenCode without `session/set_config_option`: stop sweeping cleanly.
                self.sweep.clear();
                return AcpProbeStep::Finish;
            }
            return self.send_next_model(sid);
        }
        let r = &msg["result"];
        let ret_model = adapters::acp::opencode_config_model_id(r);
        let model_id = ret_model.as_deref().unwrap_or(target_model.as_str());
        if r["configOptions"].is_array() && (ret_model.is_none() || model_id == target_model) {
            let levels = adapters::acp::opencode_effort_option(r)
                .map(|o| o.levels)
                .unwrap_or_default();
            if let Some(m) = out.models.iter_mut().find(|m| m.id == model_id) {
                m.efforts = levels;
                Self::mark_inspected(out, model_id);
            }
        }
        self.send_next_model(sid)
    }

    fn delete_session_method(&self) -> Option<&'static str> {
        Some("session/delete")
    }
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::opencode::ID, crate::agents::opencode::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::opencode::ID))?;
    run_acp_probe(
        crate::agents::opencode::ID,
        &program,
        crate::adapters::acp::OpencodeDialect::new().acp_arg(),
        crate::adapters::acp::OpencodeDialect::new().client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        OpencodeAcpProbe::new(),
    )
    .await
}

/// Parse OpenCode v2 `GET /api/experimental/usage/limits` `data` object (`UsageLimits.Info`).
pub(crate) fn parse_opencode_usage_limits(data: &Value) -> UsageSlice {
    let mut out = UsageSlice::default();
    if !data.is_object() {
        return out;
    }
    let workspace = &data["workspace"];
    out.identity = workspace["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| workspace["id"].as_str().map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string);

    let mut has_go = false;
    if let Some(go) = data["go"].as_object() {
        for (field, fallback_label, label_key) in [
            ("rolling", "OpenCode Go · Rolling", "quota.opencodeGoRolling"),
            ("weekly", "OpenCode Go · Weekly", "quota.opencodeGoWeekly"),
            ("monthly", "OpenCode Go · Monthly", "quota.opencodeGoMonthly"),
        ] {
            if let Some(m) = go.get(field).filter(|v| v.is_object()) {
                has_go = true;
                let pct = m["percent"].as_f64().map(round_pct);
                out.windows.push(QuotaWindow {
                    label: fallback_label.to_string(),
                    label_key: Some(label_key.to_string()),
                    label_params: None,
                    used_percent: json!(pct),
                    resets_at: json_epoch_ms(&m["resetsAt"]),
                    detail: None,
                    detail_i18n: None,
                });
            }
        }
    }

    let mut has_budgets = false;
    for b in data["budgets"].as_array().into_iter().flatten() {
        if !b.is_object() {
            continue;
        }
        has_budgets = true;
        let spent = b["spent"].as_f64().unwrap_or(0.0);
        let limit = b["limit"].as_f64().unwrap_or(0.0);
        let scope_label = {
            let model_names: Vec<&str> = b["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    m["name"]
                        .as_str()
                        .or_else(|| m["modelID"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .collect();
            let vendors: Vec<&str> = b["vendors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .collect();
            if !model_names.is_empty() {
                if model_names.len() <= 2 {
                    Some(model_names.join(", "))
                } else {
                    Some(format!(
                        "{}, {} +{}",
                        model_names[0],
                        model_names[1],
                        model_names.len() - 2
                    ))
                }
            } else if !vendors.is_empty() {
                Some(vendors.join(", "))
            } else {
                None
            }
        };
        let (label, label_key, label_params) = match scope_label {
            Some(scope) => (
                format!("Console Budget · {scope}"),
                Some("quota.opencodeBudgetScope".to_string()),
                label_params_map(&[("scope", json!(scope))]),
            ),
            None => (
                "Console Budget".to_string(),
                Some("quota.opencodeBudgetAll".to_string()),
                None,
            ),
        };
        let (used_percent, detail, detail_i18n) = if limit > 0.0 {
            (
                json!(round_pct(spent / limit * 100.0)),
                Some(format!("${spent:.2} / ${limit:.2}")),
                None,
            )
        } else {
            let used_str = format!("${spent:.2}");
            (
                Value::Null,
                Some(format!("Used {used_str}")),
                Some(ErrorDetail::new("quota.usedAmount").param("used", used_str)),
            )
        };
        out.windows.push(QuotaWindow {
            label,
            label_key,
            label_params,
            used_percent,
            resets_at: json_epoch_ms(&b["resetsAt"]),
            detail,
            detail_i18n,
        });
    }

    out.plan = if has_go {
        Some("OpenCode Go".to_string())
    } else if has_budgets {
        Some("OpenCode Console".to_string())
    } else {
        None
    };
    out
}

async fn fetch_opencode_console_limits(settings: &DaemonSettings) -> Result<UsageSlice> {
    let prog = crate::tools::resolve_agent_binary(crate::agents::opencode::ID, crate::agents::opencode::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::opencode::ID))?;
    let args = vec![
        "api".to_string(),
        "--standalone".to_string(),
        "GET".to_string(),
        "/api/experimental/usage/limits".to_string(),
    ];
    let mut cmd: tokio::process::Command = adapters::std_command(&prog, &args).into();
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let child = crate::proctree::spawn(cmd)
        .map_err(|e| anyhow!("Failed to run opencode api: {e}"))?;
    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .map_err(|_| {
            AppError::i18n("quota.probeTimeout", "Timed out querying opencode")
                .param("tool", crate::agents::opencode::ID)
        })??;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("opencode api exited with error");
        bail!("{msg}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(UsageSlice::default());
    }
    let v: Value = serde_json::from_str(trimmed).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    Ok(parse_opencode_usage_limits(&v["data"]))
}

pub(crate) fn build_opencode_quota(
    console: Option<Result<UsageSlice>>,
    chatgpt: Option<Result<UsageSlice>>,
    providers_label: Option<String>,
    has_any_auth: bool,
) -> Result<Value> {
    let mut windows = Vec::new();
    let mut plans = Vec::new();
    let mut identities = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;

    for slice_res in [console, chatgpt].into_iter().flatten() {
        match slice_res {
            Ok(slice) => {
                windows.extend(slice.windows);
                if let Some(p) = slice.plan {
                    if !plans.contains(&p) {
                        plans.push(p);
                    }
                }
                if let Some(id) = slice.identity {
                    if !identities.contains(&id) {
                        identities.push(id);
                    }
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    // Do not turn a total probe failure into a cached Ok(QuotaInfo); let probe::quota_for_agent skip caching and surface the error.
    if windows.is_empty() {
        if let Some(e) = first_err {
            return Err(e);
        }
    }

    let plan_val = if !plans.is_empty() {
        json!(plans.join(" · "))
    } else if windows.is_empty() {
        providers_label.map(|s| json!(s)).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let email_val = if !identities.is_empty() {
        json!(identities.join(" · "))
    } else {
        Value::Null
    };

    let (note, note_detail) = if let Some(e) = first_err {
        // Partial success: keep the windows that succeeded and surface the secondary source failure beneath them.
        (
            Some(format!("Failed to read usage: {e}")),
            Some(
                ErrorDetail::new("quota.usageReadFailed")
                    .param_cause("cause", err_detail(&e), e.to_string()),
            ),
        )
    } else if !windows.is_empty() {
        (None, None)
    } else if has_any_auth {
        (
            Some("Connected via API key or third-party providers (no OpenCode Go or ChatGPT OAuth subscription quota)".to_string()),
            Some(ErrorDetail::new("quota.opencodeApiKeyOnlyNote")),
        )
    } else {
        (
            Some("No OpenCode account or providers connected yet; open Account Manager to sign in or add an API key".to_string()),
            Some(ErrorDetail::new("quota.opencodeNotConnected")),
        )
    };

    Ok(QuotaInfo {
        account: json!({
            "plan": plan_val,
            "email": email_val,
        }),
        windows,
        note,
        note_detail,
    }
    .to_value())
}

/// Probe OpenCode quota: OpenCode Go / Console budgets via `opencode api --standalone GET /api/experimental/usage/limits`
/// plus optional ChatGPT OAuth quota when OpenCode holds an active `openai` OAuth credential.
pub(crate) async fn opencode_account(settings: &DaemonSettings) -> Result<Value> {
    let (creds, env_vars, providers_label, openai_oauth) = tokio::task::spawn_blocking(|| {
        let db = crate::adapters::acp::opencode::opencode_db_path();
        let creds = db
            .as_deref()
            .map(super::provider_auth::read_opencode_credentials)
            .unwrap_or_default();
        let env_vars = super::provider_auth::opencode_detected_env_vars();
        let providers_label = db
            .as_deref()
            .and_then(|p| super::provider_auth::opencode_tool_summary_from_db(p).1);
        let openai_oauth = db
            .as_deref()
            .and_then(|p| super::provider_auth::read_active_oauth_token(p, "openai"));
        (creds, env_vars, providers_label, openai_oauth)
    })
    .await?;

    let has_opencode_console = creds
        .iter()
        .any(|c| c.provider_id.eq_ignore_ascii_case("opencode"))
        || env_vars.iter().any(|v| v == "OPENCODE_API_KEY");
    let has_any_auth = !creds.is_empty() || !env_vars.is_empty();

    let console_fut = async {
        if has_opencode_console {
            Some(fetch_opencode_console_limits(settings).await)
        } else {
            None
        }
    };
    let chatgpt_fut = async {
        if let Some(oauth) = openai_oauth {
            match tokio::task::spawn_blocking(move || fetch_chatgpt_wham_usage(&oauth)).await {
                Ok(res) => Some(res),
                Err(e) => Some(Err(anyhow!("ChatGPT quota task failed: {e}"))),
            }
        } else {
            None
        }
    };

    let (console_res, chatgpt_res) = tokio::join!(console_fut, chatgpt_fut);
    build_opencode_quota(console_res, chatgpt_res, providers_label, has_any_auth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::common::chatgpt_wham::{decode_jwt_chatgpt_claims, parse_chatgpt_wham_usage};
    use crate::probe::{AcpProbe, ModelsProbe, Step};

    #[test]
    fn opencode_acp_probe_sweeps_per_model_efforts_and_handles_v1_fallback() {
        let mut st = AcpProbe::new("/tmp/probe".into(), None, OpencodeAcpProbe::new());
        let Step::Send(msgs) =
            st.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}}))
        else {
            panic!("expected session/new");
        };
        assert_eq!(msgs[0]["method"], "session/new");

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "ses_oc_1",
                "configOptions": [
                    {
                        "id": "model",
                        "category": "model",
                        "currentValue": "google-ai-plan/gemini-4-hydrogen",
                        "options": [
                            {"value": "google-ai-plan/gemini-3.5-flash-lite", "name": "Flash-Lite"},
                            {"value": "google-ai-plan/gemini-4-hydrogen", "name": "Hydrogen"},
                            {"value": "opencode/big-pickle", "name": "Big Pickle"}
                        ]
                    },
                    {
                        "id": "effort",
                        "category": "thought_level",
                        "currentValue": "default",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"},
                            {"value": "xhigh", "name": "Xhigh"},
                            {"value": "default", "name": "Default"}
                        ]
                    }
                ]
            }
        })) else {
            panic!("expected first per-model set_config_option");
        };
        assert_eq!(st.out.models[0].id, "google-ai-plan/gemini-4-hydrogen");
        assert_eq!(st.out.models[0].efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(msgs[0]["method"], "session/set_config_option");
        assert_eq!(msgs[0]["params"]["configId"], "model");
        assert_eq!(msgs[0]["params"]["value"], "google-ai-plan/gemini-3.5-flash-lite");
        let req1 = msgs[0]["id"].as_u64().unwrap();

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": req1,
            "result": {
                "configOptions": [
                    {"id": "model", "category": "model", "currentValue": "google-ai-plan/gemini-3.5-flash-lite", "options": []},
                    {
                        "id": "effort",
                        "category": "thought_level",
                        "currentValue": "default",
                        "options": [
                            {"value": "minimal", "name": "Minimal"},
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"},
                            {"value": "default", "name": "Default"}
                        ]
                    }
                ]
            }
        })) else {
            panic!("expected second per-model set_config_option");
        };
        assert_eq!(msgs[0]["params"]["value"], "opencode/big-pickle");
        let req2 = msgs[0]["id"].as_u64().unwrap();

        // Commands pushed asynchronously during the effort sweep satisfy the cache without extra drain.
        assert!(matches!(
            st.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [{"name": "init", "description": "Initialize project"}]
                    }
                }
            })),
            Step::Wait
        ));
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": req2,
            "result": {
                "configOptions": [
                    {"id": "model", "category": "model", "currentValue": "opencode/big-pickle", "options": []}
                ]
            }
        })) else {
            panic!("expected session/delete after sweep");
        };
        assert_eq!(msgs[0]["method"], "session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "ses_oc_1");
        assert!(matches!(
            st.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            Step::Done
        ));
        assert_eq!(st.out.commands.len(), 1);
        assert_eq!(st.out.commands[0].name, "init");
        assert_eq!(st.out.models[1].id, "google-ai-plan/gemini-3.5-flash-lite");
        assert_eq!(st.out.models[1].efforts, vec!["minimal", "low", "medium", "high"]);
        assert_eq!(st.out.models[2].id, "opencode/big-pickle");
        assert!(st.out.models[2].efforts.is_empty());
        let complete = ModelsProbe {
            models: st.out.models.clone(),
            authoritative_efforts: st.out.authoritative_efforts.clone(),
        };
        assert!(complete.efforts_complete(), "all 3 models were inspected");

        let mut v1 = AcpProbe::new("/tmp/probe".into(), None, OpencodeAcpProbe::new());
        let _ = v1.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}}));
        let Step::Send(msgs) = v1.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "ses_oc_v1",
                "configOptions": [{
                    "id": "model",
                    "currentValue": "m1",
                    "options": [{"value": "m1", "name": "M1"}, {"value": "m2", "name": "M2"}, {"value": "m3", "name": "M3"}]
                }]
            }
        })) else {
            panic!("expected sweep request");
        };
        let req_v1 = msgs[0]["id"].as_u64().unwrap();
        assert!(matches!(
            v1.on_message(&json!({
                "jsonrpc": "2.0",
                "id": req_v1,
                "error": {"code": -32601, "message": "Method not found"}
            })),
            Step::Drain(d) if d == crate::probe::ACP_COMMANDS_DRAIN
        ));
        let Step::Send(msgs) = v1.on_drain_elapsed() else {
            panic!("expected session/delete after drain timeout on -32601");
        };
        assert_eq!(msgs[0]["method"], "session/delete");
        assert!(v1.dialect.sweep.is_empty());
        let partial_v1 = ModelsProbe {
            models: v1.out.models.clone(),
            authoritative_efforts: v1.out.authoritative_efforts.clone(),
        };
        assert!(!partial_v1.efforts_complete());
        assert_eq!(
            partial_v1.authoritative_efforts.unwrap(),
            HashSet::from(["m1".to_string()])
        );

        let mut partial = AcpProbe::new("/tmp/probe".into(), None, OpencodeAcpProbe::new());
        let _ =
            partial.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}}));
        let Step::Send(msgs) = partial.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "ses_oc_partial",
                "configOptions": [{
                    "id": "model",
                    "currentValue": "m1",
                    "options": [{"value": "m1", "name": "M1"}, {"value": "m2", "name": "M2"}, {"value": "m3", "name": "M3"}]
                }]
            }
        })) else {
            panic!("expected first sweep");
        };
        let req_m2 = msgs[0]["id"].as_u64().unwrap();
        partial.dialect.deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(matches!(
            partial.on_message(&json!({
                "jsonrpc": "2.0",
                "id": req_m2,
                "error": {"code": -32602, "message": "temporary model error"}
            })),
            Step::Drain(d) if d == crate::probe::ACP_COMMANDS_DRAIN
        ));
        let Step::Send(msgs) = partial.on_drain_elapsed() else {
            panic!("expected session/delete after budget expired and drain elapsed");
        };
        assert_eq!(msgs[0]["method"], "session/delete");
        let probe_res = ModelsProbe {
            models: partial.out.models.clone(),
            authoritative_efforts: partial.out.authoritative_efforts.clone(),
        };
        assert!(!probe_res.efforts_complete());
        assert_eq!(
            probe_res.authoritative_efforts.unwrap(),
            HashSet::from(["m1".to_string()])
        );
    }

    #[test]
    fn opencode_usage_limits_parses_go_and_budgets() {
        let data = json!({
            "workspace": {
                "id": "wrk_123",
                "name": "Acme Workspace",
                "usageURL": "https://opencode.ai/workspace/wrk_123/usage"
            },
            "go": {
                "rolling": { "percent": 42.34, "limited": false, "resetsAt": 1796990000000_i64 },
                "weekly": { "percent": 18.0, "limited": false, "resetsAt": 1797500000000_i64 },
                "monthly": { "percent": 65.5, "limited": false, "resetsAt": 1799000000000_i64 }
            },
            "budgets": [
                {
                    "id": "bdg_1",
                    "limit": 100.0,
                    "spent": 23.45,
                    "scope": "combined",
                    "per": "set",
                    "coverage": "all",
                    "models": [],
                    "vendors": [],
                    "picked": true,
                    "shared": false,
                    "resetsAt": 1799000000000_i64
                },
                {
                    "id": "bdg_2",
                    "limit": 50.0,
                    "spent": 12.5,
                    "scope": "combined",
                    "per": "model",
                    "coverage": "models",
                    "models": [{"providerID": "anthropic", "modelID": "claude-sonnet-4-6", "name": "Claude Sonnet"}],
                    "vendors": ["anthropic"],
                    "picked": true,
                    "shared": false,
                    "resetsAt": 1799000000000_i64
                }
            ]
        });
        let slice = parse_opencode_usage_limits(&data);
        assert_eq!(slice.plan.as_deref(), Some("OpenCode Go"));
        assert_eq!(slice.identity.as_deref(), Some("Acme Workspace"));
        assert_eq!(slice.windows.len(), 5);
        assert_eq!(slice.windows[0].label_key.as_deref(), Some("quota.opencodeGoRolling"));
        assert_eq!(slice.windows[0].used_percent, json!(42.3));
        assert_eq!(slice.windows[0].resets_at, json!(1796990000000_i64));
        assert_eq!(slice.windows[1].label_key.as_deref(), Some("quota.opencodeGoWeekly"));
        assert_eq!(slice.windows[2].label_key.as_deref(), Some("quota.opencodeGoMonthly"));
        assert_eq!(slice.windows[3].label_key.as_deref(), Some("quota.opencodeBudgetAll"));
        assert_eq!(slice.windows[3].detail.as_deref(), Some("$23.45 / $100.00"));
        assert_eq!(slice.windows[3].used_percent, json!(23.5));
        assert_eq!(slice.windows[4].label_key.as_deref(), Some("quota.opencodeBudgetScope"));
        assert_eq!(
            slice.windows[4].label_params.as_ref().unwrap()["scope"],
            json!("Claude Sonnet")
        );
        assert_eq!(slice.windows[4].detail.as_deref(), Some("$12.50 / $50.00"));
    }

    #[test]
    fn opencode_chatgpt_wham_usage_and_merge() {
        use base64::Engine;
        let payload = json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct_xyz" },
            "https://api.openai.com/profile": { "email": "dev@example.com" }
        });
        let jwt = format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
        );
        let (acct, email) = decode_jwt_chatgpt_claims(&jwt);
        assert_eq!(acct.as_deref(), Some("acct_xyz"));
        assert_eq!(email.as_deref(), Some("dev@example.com"));

        let wham = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 27.5,
                    "limit_window_seconds": 18000,
                    "reset_at": 1796990000_i64
                },
                "secondary_window": {
                    "used_percent": 61,
                    "limit_window_seconds": 604800,
                    "reset_at": 1797500000_i64
                }
            }
        });
        let cg = parse_chatgpt_wham_usage(&wham, email.as_deref());
        assert_eq!(cg.plan.as_deref(), Some("ChatGPT Plus"));
        assert_eq!(cg.identity.as_deref(), Some("dev@example.com"));
        assert_eq!(cg.windows.len(), 2);
        assert_eq!(cg.windows[0].label_key.as_deref(), Some("quota.groupFiveHour"));
        assert_eq!(cg.windows[0].label_params.as_ref().unwrap()["group"], json!("ChatGPT"));
        assert_eq!(cg.windows[0].resets_at, json!(1796990000000_i64));
        assert_eq!(cg.windows[1].label_key.as_deref(), Some("quota.groupWeekly"));

        let go = parse_opencode_usage_limits(&json!({
            "workspace": { "id": "w1", "name": "My WS", "usageURL": "https://opencode.ai" },
            "go": {
                "rolling": { "percent": 10, "limited": false, "resetsAt": 1796990000000_i64 },
                "weekly": { "percent": 20, "limited": false, "resetsAt": 1797500000000_i64 },
                "monthly": { "percent": 30, "limited": false, "resetsAt": 1799000000000_i64 }
            },
            "budgets": []
        }));
        let merged =
            build_opencode_quota(Some(Ok(go)), Some(Ok(cg)), Some("OpenCode, OpenAI".into()), true)
                .unwrap();
        assert_eq!(merged["windows"].as_array().unwrap().len(), 5);
        assert_eq!(merged["account"]["plan"], json!("OpenCode Go · ChatGPT Plus"));
        assert_eq!(merged["account"]["email"], json!("My WS · dev@example.com"));
        assert!(merged["note"].is_null());

        let go_again = parse_opencode_usage_limits(&json!({
            "workspace": { "id": "w1", "name": "My WS", "usageURL": "https://opencode.ai" },
            "go": {
                "rolling": { "percent": 10, "limited": false, "resetsAt": 1796990000000_i64 }
            },
            "budgets": []
        }));
        let partial = build_opencode_quota(
            Some(Ok(go_again)),
            Some(Err(anyhow!("ChatGPT login expired"))),
            Some("OpenCode, OpenAI".into()),
            true,
        )
        .unwrap();
        assert_eq!(partial["windows"].as_array().unwrap().len(), 1);
        assert_eq!(partial["noteDetail"]["key"], json!("quota.usageReadFailed"));

        assert!(build_opencode_quota(
            Some(Err(anyhow!("network timeout"))),
            None,
            Some("OpenCode".into()),
            true,
        )
        .is_err());

        let api_only =
            build_opencode_quota(None, None, Some("OpenAI, Anthropic".into()), true).unwrap();
        assert_eq!(api_only["windows"].as_array().unwrap().len(), 0);
        assert_eq!(api_only["account"]["plan"], json!("OpenAI, Anthropic"));
        assert_eq!(api_only["noteDetail"]["key"], json!("quota.opencodeApiKeyOnlyNote"));

        let empty = build_opencode_quota(None, None, None, false).unwrap();
        assert_eq!(empty["noteDetail"]["key"], json!("quota.opencodeNotConnected"));
    }
}
