//! Qoder CLI ACP model probe and stream-json credit quota probe.

use crate::adapters::acp::AcpDialect;
use crate::probe::{
    converse_env, fmt_num, run_acp_probe, tool_not_found_err, DefaultAcpProbe, Probe, ProbeEnv,
    QuotaInfo, QuotaWindow, Step, MODELS_TIMEOUT,
};
use anyhow::Result;
use serde_json::{json, Value};
use yi_proto::*;

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::qoder::ID, crate::agents::qoder::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::qoder::ID))?;
    run_acp_probe(
        crate::agents::qoder::ID,
        &program,
        crate::adapters::acp::QoderDialect::new().acp_arg(),
        crate::adapters::acp::QoderDialect::new().client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        DefaultAcpProbe {
            delete_method: Some("session/delete"),
        },
    )
    .await
}

/// Qoder: send `get_usage_info` over the stream-json control protocol (`--no-session-persistence` avoids leaving an empty session).
pub(crate) async fn qoder_account(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let program = crate::tools::resolve_agent_binary(crate::agents::qoder::ID, crate::agents::qoder::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::qoder::ID))?;
    let mut account = Value::Null;
    let mut quota = Value::Null;
    let init = json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}});
    converse_env(
        crate::agents::qoder::ID,
        &program,
        penv,
        &["-p", "--no-session-persistence", "--input-format", "stream-json", "--output-format", "stream-json"],
        vec![init],
        |v| {
            if v["type"] != "control_response" {
                return Step::Wait;
            }
            let r = &v["response"]["response"];
            match v["response"]["request_id"].as_str() {
                Some("init") => {
                    account = r["account"].clone();
                    Step::Send(vec![json!({"type":"control_request","request_id":"usage",
                        "request":{"subtype":"get_usage_info"}})])
                }
                Some("usage") => {
                    quota = qoder_quota(&account, r);
                    Step::Done
                }
                _ => Step::Wait,
            }
        },
    )
    .await?;
    Ok(quota)
}

pub(crate) fn qoder_quota(account: &Value, r: &Value) -> Value {
    let u = &r["usage"];
    let reset = u["expiresAt"]
        .as_i64()
        .filter(|v| *v > 0)
        .map(|v| json!(v))
        .unwrap_or(Value::Null);
    let mut windows: Vec<QuotaWindow> = vec![];
    let push_pkg = |windows: &mut Vec<QuotaWindow>,
                    label: &str,
                    label_key: Option<&str>,
                    q: &Value,
                    total_key: &str,
                    resets_at: &Value| {
        let total = q[total_key].as_f64().unwrap_or(0.0);
        let used = q["used"].as_f64().unwrap_or(0.0);
        if total <= 0.0 && used <= 0.0 {
            return;
        }
        let pct = q["percentage"]
            .as_f64()
            .or((total > 0.0).then(|| used / total * 100.0));
        windows.push(QuotaWindow {
            label: label.to_string(),
            label_key: label_key.map(str::to_string),
            label_params: None,
            used_percent: json!(pct),
            resets_at: resets_at.clone(),
            detail: Some(format!("{} / {}", fmt_num(used), fmt_num(total))),
            detail_i18n: None,
        });
    };
    if u["userQuota"].is_object() {
        push_pkg(
            &mut windows,
            "Plan Credits",
            Some("quota.planCredits"),
            &u["userQuota"],
            "total",
            &reset,
        );
    }
    if u["addOnQuota"].is_object() {
        push_pkg(
            &mut windows,
            "Add-on Credits",
            Some("quota.addOnCredits"),
            &u["addOnQuota"],
            "total",
            &Value::Null,
        );
    }
    if u["orgResourcePackage"].is_object() {
        push_pkg(
            &mut windows,
            "Team Resource Pack",
            Some("quota.teamResourcePack"),
            &u["orgResourcePackage"],
            "cap",
            &reset,
        );
    }
    for p in u["dedicatedResourcePackages"].as_array().into_iter().flatten() {
        if p["available"].as_bool() == Some(false) {
            continue;
        }
        let upstream_label = p["displayLabels"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|l| l["dimension"] == "title")
            .and_then(|l| {
                l["valueI18n"]["en-US"]
                    .as_str()
                    .or_else(|| l["valueI18n"]["en"].as_str())
                    .or_else(|| l["value"].as_str())
                    .or_else(|| l["valueI18n"]["zh-CN"].as_str())
            })
            .or_else(|| p["name"].as_str())
            .filter(|s| !s.is_empty());
        let (label, label_key) = match upstream_label {
            Some(l) => (l, None),
            None => ("Dedicated Resource Pack", Some("quota.dedicatedResourcePack")),
        };
        let pkg_reset = p["expiresAt"]
            .as_i64()
            .filter(|v| *v > 0)
            .map(|v| json!(v))
            .unwrap_or(Value::Null);
        push_pkg(&mut windows, label, label_key, p, "total", &pkg_reset);
    }
    let (note, note_detail) = if windows.is_empty() {
        if let Some(raw_err) = r["usage_error"].as_str().filter(|s| !s.is_empty()) {
            (Some(raw_err.to_string()), None)
        } else {
            (
                Some(
                    "No quota details returned for this account; check qoder.com/account/usage"
                        .to_string(),
                ),
                Some(ErrorDetail::new("quota.qoderNoDetails")),
            )
        }
    } else {
        (None, None)
    };
    QuotaInfo {
        account: json!({
            "email": account["email"].as_str().or(account["name"].as_str()),
            "plan": account["subscriptionType"],
        }),
        windows,
        note,
        note_detail,
    }
    .to_value()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qoder_quota_shape() {
        let q = qoder_quota(
            &json!({"email":"u@qoder.com","subscriptionType":"Pro"}),
            &json!({"usage":{"expiresAt":1794672000000i64,"userQuota":{"total":2000,"used":1096,"percentage":55},
                "addOnQuota":{"total":3100,"used":2200,"percentage":71},
                "dedicatedResourcePackages":[{"name":"act","total":1024,"used":415,"percentage":41,
                    "expiresAt":1793462339000i64,"available":true,
                    "displayLabels":[{"dimension":"title","valueI18n":{"en-US":"SOTA Dedicated Credits"}}]}]}}),
        );
        assert_eq!(q["account"]["plan"], "Pro");
        assert_eq!(q["windows"].as_array().unwrap().len(), 3);
        assert_eq!(q["windows"][0]["label"], "Plan Credits");
        assert_eq!(q["windows"][0]["labelKey"], "quota.planCredits");
        assert_eq!(q["windows"][0]["detail"], "1096 / 2000");
        assert_eq!(q["windows"][1]["label"], "Add-on Credits");
        assert_eq!(q["windows"][1]["labelKey"], "quota.addOnCredits");
        assert_eq!(q["windows"][2]["label"], "SOTA Dedicated Credits");
    }
}
