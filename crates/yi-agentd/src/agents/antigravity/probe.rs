//! Antigravity CLI ACP model probe, `/usage` quota probe, and Gemini API-key endpoint probe.

use crate::adapters;
use crate::adapters::acp::AcpDialect;
use crate::probe::{
    converse_env, fetch_models_count, label_params_map, run_acp_probe, tool_not_found_err,
    AcpProbeDialect, Probe, ProbeEnv, QuotaInfo, QuotaWindow, Step, MODELS_TIMEOUT,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use yi_proto::*;

struct AntigravityAcpProbe;

impl AcpProbeDialect for AntigravityAcpProbe {
    fn parse_models(&mut self, result: &Value) -> Vec<ModelOption> {
        adapters::acp::antigravity_models(result)
    }
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::antigravity::ID, crate::agents::antigravity::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::antigravity::ID))?;
    run_acp_probe(
        crate::agents::antigravity::ID,
        &program,
        crate::adapters::acp::AntigravityDialect::new().acp_arg(),
        crate::adapters::acp::AntigravityDialect::new().client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        AntigravityAcpProbe,
    )
    .await
}

/// Antigravity: `agy -p /usage` answers without starting a turn, and `--output-format json`
/// carries the data under `command.data` (the slash command never reaches the model).
pub(crate) async fn antigravity_account(
    settings: &DaemonSettings,
    penv: &ProbeEnv,
) -> Result<Value> {
    let program = crate::tools::resolve_agent_binary(crate::agents::antigravity::ID, crate::agents::antigravity::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::antigravity::ID))?;
    let mut data = Value::Null;
    converse_env(
        crate::agents::antigravity::ID,
        &program,
        penv,
        &["-p", "/usage", "--output-format", "json"],
        vec![],
        |v| {
            if v.get("status").is_none() {
                return Step::Wait;
            }
            data = v.clone();
            Step::Done
        },
    )
    .await?;
    if data["status"] != "SUCCESS" {
        if let Some(err) = data["error"].as_str().filter(|e| !e.is_empty()) {
            bail!("{err}");
        }
        bail!(AppError::i18n(
            "quota.agyNoQuota",
            "agy did not return quota data",
        ));
    }
    let mut q = antigravity_quota(&data["command"]["data"]);
    if let Some(email) = &penv.identity.email {
        q["account"]["email"] = json!(email);
    }
    if let Some(plan) = &penv.identity.plan {
        q["account"]["plan"] = json!(plan);
    }
    Ok(q)
}

/// `/usage` data: groups of models sharing a 5-hour and a weekly bucket, each with remaining_fraction and reset_time.
pub(crate) fn antigravity_quota(usage: &Value) -> Value {
    let mut windows: Vec<QuotaWindow> = vec![];
    for g in usage["groups"].as_array().into_iter().flatten() {
        // "Gemini Models" -> "Gemini", "Claude and GPT models" -> "Claude / GPT": the cards are narrow
        let group = g["name"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches(" Models")
            .trim_end_matches(" models")
            .replace(" and ", " / ");
        for b in g["buckets"].as_array().into_iter().flatten() {
            let (label, label_key, label_params) = match b["window"].as_str() {
                Some("5h") if group.is_empty() => {
                    ("5-hour".to_string(), Some("quota.fiveHour".to_string()), None)
                }
                Some("5h") => (
                    format!("{group} 5-hour"),
                    Some("quota.groupFiveHour".to_string()),
                    label_params_map(&[("group", json!(group))]),
                ),
                Some("weekly") if group.is_empty() => {
                    ("Weekly".to_string(), Some("quota.weekly".to_string()), None)
                }
                Some("weekly") => (
                    format!("{group} Weekly"),
                    Some("quota.groupWeekly".to_string()),
                    label_params_map(&[("group", json!(group))]),
                ),
                _ => {
                    let window = b["name"].as_str().unwrap_or("");
                    let lbl = if group.is_empty() {
                        window.to_string()
                    } else {
                        format!("{group} {window}")
                    };
                    (lbl, None, None)
                }
            };
            let used = b["remaining_fraction"]
                .as_f64()
                .map(|r| ((1.0 - r) * 1000.0).round() / 10.0);
            let resets_at = match &b["reset_time"] {
                Value::String(s) if crate::util::parse_iso(s).is_some_and(|ms| ms > 0) => {
                    Value::String(s.clone())
                }
                Value::Number(n) if n.as_i64().is_some_and(|ms| ms > 0) => Value::Number(n.clone()),
                _ => Value::Null,
            };
            windows.push(QuotaWindow {
                label,
                label_key,
                label_params,
                used_percent: json!(used),
                resets_at,
                detail: None,
                detail_i18n: None,
            });
        }
    }
    QuotaInfo {
        account: json!({}),
        windows,
        note: None,
        note_detail: None,
    }
    .to_value()
}

pub(crate) fn test_api_key(cfg: &ApiKeyConfig) -> Result<usize> {
    let key = cfg.api_key.trim();
    let token = cfg.auth_token.trim();
    if key.is_empty() && token.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.apiKeyRequired",
            "API key is required",
        ));
    }
    let base = cfg.base_url.trim().trim_end_matches('/');
    let b = if base.is_empty() {
        "https://generativelanguage.googleapis.com"
    } else {
        base
    };
    let url = format!("{b}/v1beta/models");
    fetch_models_count(&url, &[("x-goog-api-key", key)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cut from `agy -p /usage --output-format json` (1.5.7 / 1.5.20).
    #[test]
    fn antigravity_quota_shape() {
        let usage = json!({"groups":[
            {"name":"Gemini Models","buckets":[
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.9897445440292358,"reset_time":"2026-11-19T22:11:03Z"},
                {"id":"gemini-5h","window":"5h","remaining_fraction":0.9891058206558228,"reset_time":"2026-11-13T03:11:03Z"}]},
            {"name":"Claude and GPT models","buckets":[
                {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
                {"id":"3p-5h","window":"5h","remaining_fraction":0,"reset_time":"2026-11-13T03:16:47Z"}]}]});
        let q = antigravity_quota(&usage);
        assert_eq!(q["windows"][0]["label"], "Gemini Weekly");
        assert_eq!(q["windows"][0]["labelKey"], "quota.groupWeekly");
        assert_eq!(q["windows"][0]["labelParams"]["group"], "Gemini");
        assert_eq!(q["windows"][0]["usedPercent"], 1.0);
        assert_eq!(q["windows"][1]["label"], "Gemini 5-hour");
        assert_eq!(q["windows"][1]["labelKey"], "quota.groupFiveHour");
        assert_eq!(q["windows"][2]["label"], "Claude / GPT Weekly");
        assert_eq!(q["windows"][2]["usedPercent"], 0.0);
        assert!(q["windows"][2]["resetsAt"].is_null());
        assert_eq!(q["windows"][3]["label"], "Claude / GPT 5-hour");
        assert_eq!(q["windows"][3]["usedPercent"], 100.0);
        assert_eq!(q["windows"][3]["resetsAt"], "2026-11-13T03:16:47Z");
        assert!(q["note"].is_null());
    }
}
