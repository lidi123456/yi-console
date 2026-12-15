//! CodeBuddy Code ACP model probe and billing meter quota probe.

use crate::adapters::acp::AcpDialect;
use crate::probe::{
    converse, err_detail, fmt_num, run_acp_probe, tool_not_found_err, DefaultAcpProbe, Probe,
    ProbeEnv, QuotaInfo, QuotaWindow, Step, MODELS_TIMEOUT,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::time::Duration;
use yi_proto::*;

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::codebuddy::ID, crate::agents::codebuddy::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::codebuddy::ID))?;
    run_acp_probe(
        crate::agents::codebuddy::ID,
        &program,
        super::dialect::CodebuddyDialect::new().acp_arg(),
        super::dialect::CodebuddyDialect::new().client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        DefaultAcpProbe::default(),
    )
    .await
}

/// CodeBuddy: get the login token from ACP's `_codebuddy.ai/getUserInfo`, then query the backend for credit and resource pack totals.
pub(crate) async fn codebuddy_account(settings: &DaemonSettings) -> Result<Value> {
    let program = crate::tools::resolve_agent_binary(crate::agents::codebuddy::ID, crate::agents::codebuddy::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::codebuddy::ID))?;
    let mut user = Value::Null;
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
        "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
        "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}});
    converse(crate::agents::codebuddy::ID, &program, &["--acp"], vec![init], |v| {
        let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
            return Step::Wait;
        };
        let r = &v["result"];
        match id {
            1 => Step::Send(vec![json!({"jsonrpc":"2.0","id":2,"method":"_codebuddy.ai/getUserInfo","params":{}})]),
            2 => {
                user = r["userInfo"].clone();
                Step::Done
            }
            _ => Step::Wait,
        }
    })
    .await?;
    let email = user["userNickname"]
        .as_str()
        .or(user["userName"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let ent_name = user["enterpriseName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match tokio::task::spawn_blocking(move || codebuddy_usage(&user)).await? {
        Ok(q) => Ok(q),
        Err(e) => Ok(QuotaInfo {
            account: json!({"email": email, "plan": ent_name}),
            windows: vec![],
            note: Some(format!("Failed to read usage: {e}")),
            note_detail: Some(
                ErrorDetail::new("quota.usageReadFailed")
                    .param_cause("cause", err_detail(&e), e.to_string()),
            ),
        }
        .to_value()),
    }
}

fn codebuddy_call(base: &str, path: &str, token: &str, ent_id: Option<&str>) -> Result<Value> {
    let url = format!("{base}{path}");
    let mut req = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        // copilot.tencent.com answers `User-Agent: ureq/...` with HTTP 403 / code 10085 (invalid request) and no quota body.
        .header("User-Agent", "codebuddy-code")
        .header("Authorization", &format!("Bearer {token}"));
    if let Some(eid) = ent_id.filter(|s| !s.is_empty()) {
        req = req.header("X-Enterprise-Id", eid);
    }
    // Read the JSON error body. A 403 from this gateway is not always an expired login.
    let mut resp = req
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .send(&b"{}"[..])?;
    let status = resp.status().as_u16();
    let v: Value = serde_json::from_str(&resp.body_mut().read_to_string()?).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    if status == 401 || (status == 403 && v["msg"].as_str().unwrap_or("").is_empty()) {
        bail!(AppError::unauthorized(
            "account.codebuddyLoginExpired",
            "Login expired; run codebuddy once to sign in again",
        ));
    }
    if !(200..300).contains(&status) || v["data"].is_null() {
        if let Some(msg) = v["msg"].as_str().filter(|s| !s.is_empty()) {
            bail!("{msg}");
        }
        bail!(AppError::i18n(
            "quota.backendNoQuotaData",
            "Backend returned no quota data",
        ));
    }
    Ok(v)
}

fn codebuddy_usage(user: &Value) -> Result<Value> {
    let token = user["accessToken"]
        .as_str()
        .or(user["token"].as_str())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            AppError::unauthorized(
                "account.codebuddyNotLoggedIn",
                "codebuddy is not signed in",
            )
        })?;
    let base = if user["authType"].as_str() == Some("external") {
        "https://www.codebuddy.ai"
    } else {
        "https://copilot.tencent.com"
    };
    let ent_id = user["enterpriseId"].as_str().filter(|s| !s.is_empty());
    let ent = ent_id
        .and_then(|eid| {
            codebuddy_call(base, "/billing/meter/get-enterprise-user-usage", token, Some(eid)).ok()
        })
        .unwrap_or(Value::Null);
    let summary = codebuddy_call(base, "/billing/meter/get-user-resource-summary", token, ent_id)?;
    Ok(codebuddy_quota(user, &summary, &ent))
}

pub(crate) fn codebuddy_quota(user: &Value, summary: &Value, ent: &Value) -> Value {
    let num = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    let mut windows: Vec<QuotaWindow> = vec![];
    let ed = &ent["data"];
    if ed.is_object() {
        let used = num(&ed["credit"]).unwrap_or(0.0);
        let limit = num(&ed["limitNum"]).unwrap_or(0.0);
        let reset = ed["cycleEndTime"]
            .as_str()
            .or(ed["cycleResetTime"].as_str())
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        if limit < 0.0 {
            let used_s = fmt_num(used);
            windows.push(QuotaWindow {
                label: "Enterprise Shared Quota".to_string(),
                label_key: Some("quota.enterpriseSharedQuota".to_string()),
                label_params: None,
                used_percent: Value::Null,
                resets_at: reset,
                detail: Some(format!("Used {used_s}, unlimited")),
                detail_i18n: Some(ErrorDetail::new("quota.usedUnlimited").param("used", used_s)),
            });
        } else if limit > 0.0 || used > 0.0 {
            let pct = (limit > 0.0).then(|| used / limit * 100.0);
            windows.push(QuotaWindow {
                label: "Enterprise Shared Quota".to_string(),
                label_key: Some("quota.enterpriseSharedQuota".to_string()),
                label_params: None,
                used_percent: json!(pct),
                resets_at: reset,
                detail: Some(format!("{} / {}", fmt_num(used), fmt_num(limit))),
                detail_i18n: None,
            });
        }
        let gift = &ed["exclusiveGift"];
        if gift["hasGift"].as_bool() == Some(true) {
            let g_used = num(&gift["usedCredits"]).unwrap_or(0.0);
            let g_total = num(&gift["totalCredits"]).unwrap_or(0.0);
            if g_total > 0.0 || g_used > 0.0 {
                let pct = (g_total > 0.0).then(|| g_used / g_total * 100.0);
                windows.push(QuotaWindow {
                    label: "Personal Bonus Credits".to_string(),
                    label_key: Some("quota.personalBonusCredits".to_string()),
                    label_params: None,
                    used_percent: json!(pct),
                    resets_at: gift["nextResetAt"].clone(),
                    detail: Some(format!("{} / {}", fmt_num(g_used), fmt_num(g_total))),
                    detail_i18n: None,
                });
            }
        }
    }
    let sd = &summary["data"];
    for g in sd["CreditGroups"].as_array().into_iter().flatten() {
        let total = num(&g["CycleTotalCapacity"]).unwrap_or(0.0);
        let used = num(&g["CycleUsedCapacity"]).unwrap_or(0.0);
        if total <= 0.0 && used <= 0.0 {
            continue;
        }
        let pct = (total > 0.0).then(|| used / total * 100.0);
        let (label, label_key) = match g["Name"].as_str().filter(|s| !s.is_empty()) {
            Some(name) => (name.to_string(), None),
            None => ("Credits".to_string(), Some("quota.credits".to_string())),
        };
        windows.push(QuotaWindow {
            label,
            label_key,
            label_params: None,
            used_percent: json!(pct),
            resets_at: Value::Null,
            detail: Some(format!("{} / {}", fmt_num(used), fmt_num(total))),
            detail_i18n: None,
        });
    }
    let email = user["userNickname"]
        .as_str()
        .or(user["userName"].as_str())
        .filter(|s| !s.is_empty());
    let plan = sd["SubscriptionPackageName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| user["enterpriseName"].as_str().filter(|s| !s.is_empty()));
    let empty = windows.is_empty();
    QuotaInfo {
        account: json!({"email": email, "plan": plan}),
        windows,
        note: empty.then(|| "No available credit packs for this account".to_string()),
        note_detail: empty.then(|| ErrorDetail::new("quota.noAvailableCreditPacks")),
    }
    .to_value()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codebuddy_quota_shape() {
        let cb = codebuddy_quota(
            &json!({"userNickname":"Alice"}),
            &json!({"data":{"SubscriptionPackageName":"Trial","CreditGroups":[
                {"Name":"Plan Base Credits","CycleTotalCapacity":"500","CycleUsedCapacity":"500"},
                {"Name":"Purchased Credits","CycleTotalCapacity":"0","CycleUsedCapacity":"0"},
                {"Name":"Platform Bonus Credits","CycleTotalCapacity":"4800","CycleUsedCapacity":"2561.73"}
            ]}}),
            &Value::Null,
        );
        assert_eq!(cb["account"]["email"], "Alice");
        assert_eq!(cb["account"]["plan"], "Trial");
        assert_eq!(cb["windows"].as_array().unwrap().len(), 2);
        assert_eq!(cb["windows"][0]["detail"], "500 / 500");
        assert_eq!(cb["windows"][1]["detail"], "2561.73 / 4800");
    }
}
