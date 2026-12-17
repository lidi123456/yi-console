//! Claude Code model, quota, and API-key endpoint probes.

use crate::adapters;
use crate::probe::{converse_env, fetch_models_count, tool_not_found_err, Probe, ProbeEnv, QuotaInfo, QuotaWindow, Step};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use yi_proto::*;

pub(crate) async fn probe(
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    want_quota: bool,
) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::claude::ID, crate::agents::claude::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::claude::ID))?;
    let mut out = Probe::default();
    let mut account = Value::Null;
    let init = json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}});
    converse_env(
        crate::agents::claude::ID,
        &program,
        penv,
        &["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"],
        vec![init],
        |v| {
            if v["type"] != "control_response" {
                return Step::Wait;
            }
            let r = &v["response"]["response"];
            match v["response"]["request_id"].as_str() {
                Some("init") => {
                    out.models = adapters::claude::parse_models(r);
                    out.commands = adapters::claude::parse_commands(r);
                    account = r["account"].clone();
                    if !want_quota {
                        return Step::Done;
                    }
                    Step::Send(vec![json!({"type":"control_request","request_id":"usage",
                        "request":{"subtype":"get_usage"}})])
                }
                Some("usage") => {
                    out.quota = Some(claude_quota(&account, r));
                    Step::Done
                }
                _ => Step::Wait,
            }
        },
    )
    .await?;
    Ok(out)
}

pub(crate) fn claude_quota(account: &Value, r: &Value) -> Value {
    let labels = [
        ("five_hour", "5-hour", "quota.fiveHour"),
        ("seven_day", "Weekly", "quota.weekly"),
        ("seven_day_opus", "Weekly · Opus", "quota.weeklyOpus"),
        ("seven_day_sonnet", "Weekly · Sonnet", "quota.weeklySonnet"),
    ];
    let rl = &r["rate_limits"];
    let windows: Vec<QuotaWindow> = labels
        .iter()
        .filter(|(k, _, _)| rl[*k].is_object())
        .map(|(k, label, key)| QuotaWindow {
            label: (*label).to_string(),
            label_key: Some((*key).to_string()),
            label_params: None,
            used_percent: rl[*k]["utilization"].clone(),
            resets_at: rl[*k]["resets_at"].clone(),
            detail: None,
            detail_i18n: None,
        })
        .collect();
    let unavailable = !r["rate_limits_available"].as_bool().unwrap_or(false);
    QuotaInfo {
        account: json!({"email": account["email"], "plan": account["subscriptionType"]}),
        windows,
        note: unavailable.then(|| {
            "No subscription quota information for this account (e.g. API key billing)".to_string()
        }),
        note_detail: unavailable.then(|| ErrorDetail::new("quota.noSubscriptionQuota")),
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
    let b = if base.is_empty() { "https://api.anthropic.com" } else { base };
    let url = if b.ends_with("/v1") {
        format!("{b}/models")
    } else {
        format!("{b}/v1/models")
    };
    let bearer = format!("Bearer {token}");
    let auth = if key.is_empty() {
        ("Authorization", bearer.as_str())
    } else {
        ("x-api-key", key)
    };
    fetch_models_count(&url, &[("anthropic-version", "2023-06-01"), auth])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_quota_shape() {
        let c = claude_quota(
            &json!({"email":"a@b","subscriptionType":"Claude Pro"}),
            &json!({"rate_limits_available":true,"rate_limits":{
                "five_hour":{"utilization":83,"resets_at":"2026-10-28T05:29:59Z"},
                "seven_day":{"utilization":54,"resets_at":"2026-11-01T07:59:59Z"},
                "seven_day_opus":null}}),
        );
        assert_eq!(c["windows"].as_array().unwrap().len(), 2);
        assert_eq!(c["windows"][0]["label"], "5-hour");
        assert_eq!(c["windows"][0]["labelKey"], "quota.fiveHour");
        assert!(c["note"].is_null());
    }
}
