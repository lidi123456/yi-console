//! TRAE model and quota probes via official `traecli app-server` JSON-RPC
//! (with ACP `traecli acp serve` fallback for models).

use crate::agents::common::acp_effort::EffortAcpProbe;
use crate::agents::common::non_empty_str;
use crate::probe::{
    converse_in_env, probe_dir, round_pct, run_acp_probe_args, tool_not_found_err, window_label,
    Probe, ProbeEnv, QuotaInfo, QuotaWindow, Step, MODELS_TIMEOUT, TIMEOUT,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use yi_proto::*;

const CLIENT_NAME: &str = "yi-console";

fn ensure_trae_home_exists(penv: &ProbeEnv) {
    for var in ["TRAE_HOME", "TRAECLI_HOME"] {
        if let Some(dir) = penv
            .env
            .get(var)
            .filter(|s| !s.trim().is_empty())
            .map(|d| crate::paths::expand(d))
        {
            let _ = std::fs::create_dir_all(dir);
        } else if !penv.env_unset.iter().any(|u| u == var) {
            if let Some(dir) = crate::tools::host_env_var(var)
                .filter(|s| !s.trim().is_empty())
                .map(|d| crate::paths::expand(&d))
            {
                let _ = std::fs::create_dir_all(dir);
            }
        }
    }
}

fn scrub_json_value(v: &mut Value, env: &BTreeMap<String, String>) {
    match v {
        Value::String(s) => {
            let clean = super::accounts::scrub_trae_secrets(s, env);
            if clean != *s {
                *s = clean;
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scrub_json_value(item, env);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                scrub_json_value(val, env);
            }
        }
        _ => {}
    }
}

pub(crate) fn scrub_probe_err(err: anyhow::Error, env: &BTreeMap<String, String>) -> anyhow::Error {
    if env.is_empty() {
        return err;
    }
    if let Some(app) = err.downcast_ref::<AppError>() {
        let mut clean = app.clone();
        clean.message = super::accounts::scrub_trae_secrets(&clean.message, env);
        if let Some(ref mut detail) = clean.detail {
            for val in detail.params.values_mut() {
                scrub_json_value(val, env);
            }
        }
        return clean.into();
    }
    let msg = err.to_string();
    let clean = super::accounts::scrub_trae_secrets(&msg, env);
    if clean != msg {
        anyhow::anyhow!(clean)
    } else {
        err
    }
}

fn unix_ts_to_ms(v: &Value) -> Value {
    let Some(n) = v.as_i64().filter(|&n| n > 0) else {
        return Value::Null;
    };
    if n > 10_000_000_000 {
        json!(n)
    } else {
        json!(n.saturating_mul(1000))
    }
}

fn rpc_err_str(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    Some(
        e["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| e.to_string()),
    )
}

fn looks_like_auth_err(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("auth")
        || low.contains("unauthoriz")
        || low.contains("forbidden")
        || low.contains("401")
        || low.contains("403")
        || low.contains("not signed in")
        || low.contains("not logged in")
        || low.contains("login")
}

pub(crate) fn parse_trae_models(result: &Value) -> Vec<ModelOption> {
    let arr = result["data"]
        .as_array()
        .or_else(|| result["models"].as_array())
        .or_else(|| result.as_array());
    let Some(items) = arr else {
        return vec![];
    };
    let mut out = Vec::new();
    for m in items {
        if m["hidden"].as_bool() == Some(true) {
            continue;
        }
        let Some(id) = non_empty_str(&m["model"]).or_else(|| non_empty_str(&m["id"])) else {
            continue;
        };
        let name = non_empty_str(&m["displayName"]).unwrap_or(id).to_string();
        let description = m["description"].as_str().unwrap_or("").to_string();
        let efforts: Vec<String> = m["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                non_empty_str(&e["reasoningEffort"])
                    .or_else(|| non_empty_str(&e["effort"]))
                    .map(str::to_string)
            })
            .collect();
        let default_effort = non_empty_str(&m["defaultReasoningEffort"])
            .unwrap_or("")
            .to_string();
        out.push(ModelOption {
            id: id.to_string(),
            name,
            description,
            resolved: String::new(),
            efforts,
            default_effort,
        });
    }
    out
}

pub(crate) async fn probe(
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    want_quota: bool,
) -> Result<Probe> {
    ensure_trae_home_exists(penv);
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let mut out = Probe::default();
    let (mut account, mut limits_resp) = (Value::Null, Value::Null);
    let mut requires_auth = false;
    let mut init_error = None;
    let mut account_error = None;
    let mut limits_error = None;
    let mut models_error = None;
    let mut waiting = 0usize;

    let init = json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": CLIENT_NAME,
                "title": "Yi Console",
                "version": DAEMON_VERSION
            }
        }
    });
    let total_budget = if want_quota { TIMEOUT } else { MODELS_TIMEOUT };
    let deadline = Instant::now() + total_budget;
    // When probing models (which may fall back to ACP), cap app-server to half the budget so
    // app-server + ACP fallback stays safely within the overall MODELS_TIMEOUT budget.
    let app_server_timeout = if want_quota {
        total_budget
    } else {
        (total_budget / 2).max(Duration::from_secs(15))
    };

    let rpc_res = converse_in_env(
        super::ID,
        &program,
        penv,
        &["app-server"],
        &probe_dir(),
        app_server_timeout,
        vec![init],
        |v| {
            let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                return Step::Wait;
            };
            let r = &v["result"];
            match id {
                1 => {
                    if let Some(err) = rpc_err_str(v) {
                        init_error = Some(err);
                        return Step::Done;
                    }
                    let mut m = vec![
                        json!({"method": "initialized"}),
                        json!({"id": 4, "method": "model/list", "params": {}}),
                    ];
                    waiting = 1;
                    if want_quota {
                        m.push(json!({"id": 2, "method": "account/read", "params": {}}));
                        m.push(json!({"id": 3, "method": "account/rateLimits/read", "params": {}}));
                        waiting = 3;
                    }
                    return Step::Send(m);
                }
                2 => {
                    if let Some(err) = rpc_err_str(v) {
                        account_error = Some(err);
                    } else {
                        account = r["account"].clone();
                        requires_auth = r["requiresAuth"]
                            .as_bool()
                            .or_else(|| r["requiresOpenaiAuth"].as_bool())
                            .unwrap_or(false);
                    }
                }
                3 => {
                    if let Some(err) = rpc_err_str(v) {
                        limits_error = Some(err);
                    } else {
                        limits_resp = r.clone();
                    }
                }
                4 => match rpc_err_str(v) {
                    Some(err) => models_error = Some(err),
                    None => out.models = parse_trae_models(r),
                },
                _ => return Step::Wait,
            }
            waiting = waiting.saturating_sub(1);
            if waiting == 0 {
                Step::Done
            } else {
                Step::Wait
            }
        },
    )
    .await;

    if let Err(err) = rpc_res {
        if !want_quota {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem >= Duration::from_secs(5) {
                return acp_model_fallback(&program, penv, rem)
                    .await
                    .map_err(|e| scrub_probe_err(e, &penv.env));
            }
        }
        return Err(scrub_probe_err(err, &penv.env));
    }

    if let Some(err) = init_error {
        if !want_quota {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem >= Duration::from_secs(5) {
                if let Ok(acp_out) = acp_model_fallback(&program, penv, rem).await {
                    if !acp_out.models.is_empty() {
                        return Ok(acp_out);
                    }
                }
            }
        }
        let clean = super::accounts::scrub_trae_secrets(&err, &penv.env);
        bail!(AppError::i18n(
            "quota.usageReadFailed",
            format!("TRAE initialize failed: {clean}"),
        )
        .param("cause", clean));
    }

    if want_quota {
        if account.is_null() && requires_auth {
            bail!(AppError::unauthorized(
                "account.traeNotLoggedIn",
                "TRAE is not signed in. Run `traecli login` first.",
            ));
        }
        if let Some(err) = limits_error.or(account_error) {
            let clean = super::accounts::scrub_trae_secrets(&err, &penv.env);
            if looks_like_auth_err(&clean) {
                bail!(AppError::unauthorized(
                    "account.traeNotLoggedIn",
                    format!("TRAE authentication error: {clean}"),
                ));
            }
            if limits_resp.is_null() {
                bail!(AppError::i18n(
                    "quota.usageReadFailed",
                    format!("Failed to read TRAE quota: {clean}"),
                )
                .param("cause", clean));
            }
        }
        out.quota = Some(trae_quota(&account, &limits_resp));
    } else if out.models.is_empty() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem >= Duration::from_secs(5) {
            if let Ok(acp_out) = acp_model_fallback(&program, penv, rem).await {
                if !acp_out.models.is_empty() {
                    return Ok(acp_out);
                }
            }
        }
        if let Some(e) = models_error {
            let clean = super::accounts::scrub_trae_secrets(&e, &penv.env);
            bail!(AppError::i18n(
                "quota.traeModelsFailed",
                format!("TRAE failed to load model list: {clean}"),
            )
            .param("cause", clean));
        }
    }
    Ok(out)
}

async fn acp_model_fallback(program: &std::path::Path, penv: &ProbeEnv, rem: Duration) -> Result<Probe> {
    let caps = json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false});
    run_acp_probe_args(
        super::ID,
        program,
        &["acp", "serve"],
        caps,
        penv,
        rem,
        EffortAcpProbe {
            delete_method: None,
        },
    )
    .await
}

fn push_snapshot_windows(windows: &mut Vec<QuotaWindow>, rl: &Value, prefix: Option<&str>) {
    if !rl.is_object() {
        return;
    }
    for key in ["primary", "secondary"] {
        let w = &rl[key];
        if !w.is_object() {
            continue;
        }
        let (base_label, label_key, label_params) =
            window_label(w["windowDurationMins"].as_u64().unwrap_or(0));
        let (label, lk, lp) = match prefix {
            Some(p) if !p.is_empty() => (format!("{p} · {base_label}"), None, None),
            _ => (base_label, Some(label_key.to_string()), label_params),
        };
        windows.push(QuotaWindow {
            label,
            label_key: lk,
            label_params: lp,
            used_percent: w["usedPercent"].clone(),
            resets_at: unix_ts_to_ms(&w["resetsAt"]),
            detail: None,
            detail_i18n: None,
        });
    }
    if let Some(credits) = rl["credits"].as_object() {
        let unlimited = credits
            .get("unlimited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let balance = credits
            .get("balance")
            .and_then(non_empty_str);
        if unlimited {
            windows.push(QuotaWindow {
                label: "Credits".into(),
                label_key: Some("quota.credits".into()),
                label_params: None,
                used_percent: json!(0),
                resets_at: Value::Null,
                detail: Some("Unlimited".into()),
                detail_i18n: Some(ErrorDetail::new("quota.unlimited")),
            });
        } else if let Some(bal) = balance {
            windows.push(QuotaWindow {
                label: "Credits".into(),
                label_key: Some("quota.credits".into()),
                label_params: None,
                used_percent: Value::Null,
                resets_at: Value::Null,
                detail: Some(bal.to_string()),
                detail_i18n: None,
            });
        }
    }
}

pub(crate) fn trae_quota(account: &Value, resp: &Value) -> Value {
    let mut windows = Vec::new();
    let mut note = None;
    let mut note_detail = None;

    // 1. Employee / enterprise Agent Plan period usage
    if let Some(ap) = resp["agentPlan"].as_object() {
        if let Some(period) = ap.get("currentPeriod").and_then(Value::as_object) {
            let quota = period.get("quota").and_then(Value::as_f64).unwrap_or(0.0);
            let used = period.get("used").and_then(Value::as_f64).unwrap_or(0.0);
            let pct = if quota > 0.0 {
                json!(round_pct((used / quota) * 100.0))
            } else {
                Value::Null
            };
            let resets_at = period
                .get("resetsAt")
                .map(unix_ts_to_ms)
                .unwrap_or(Value::Null);
            let detail = if quota > 0.0 {
                Some(format!("{used:.1} / {quota:.1}"))
            } else {
                None
            };
            windows.push(QuotaWindow {
                label: "Agent Plan".into(),
                label_key: Some("quota.traeAgentPlan".into()),
                label_params: None,
                used_percent: pct,
                resets_at,
                detail,
                detail_i18n: None,
            });
        }
        if let Some(addon) = ap.get("addonRemainingAfp").and_then(Value::as_f64) {
            windows.push(QuotaWindow {
                label: "Add-on Quota".into(),
                label_key: Some("quota.traeAddon".into()),
                label_params: None,
                used_percent: Value::Null,
                resets_at: Value::Null,
                detail: Some(format!("{addon:.1} remaining")),
                detail_i18n: Some(
                    ErrorDetail::new("quota.remainingValue").param("value", format!("{addon:.1}")),
                ),
            });
        }
    }

    // 2. Personal subscription plan
    if let Some(pp) = resp["personalPlan"].as_object() {
        let resets_at = pp
            .get("endsAt")
            .map(unix_ts_to_ms)
            .unwrap_or(Value::Null);
        match pp.get("type").and_then(Value::as_str) {
            Some("active") => {
                let used_pct = pp
                    .get("remainingPercent")
                    .and_then(Value::as_f64)
                    .filter(|r| r.is_finite())
                    .map(|rem| json!(round_pct(100.0 - rem.clamp(0.0, 100.0))))
                    .unwrap_or(Value::Null);
                windows.push(QuotaWindow {
                    label: "Personal Plan".into(),
                    label_key: Some("quota.traePersonalPlan".into()),
                    label_params: None,
                    used_percent: used_pct,
                    resets_at,
                    detail: None,
                    detail_i18n: None,
                });
            }
            Some("unlimited") => {
                windows.push(QuotaWindow {
                    label: "Personal Plan".into(),
                    label_key: Some("quota.traePersonalPlan".into()),
                    label_params: None,
                    used_percent: json!(0),
                    resets_at,
                    detail: Some("Unlimited".into()),
                    detail_i18n: Some(ErrorDetail::new("quota.unlimited")),
                });
            }
            Some("noActiveSubscription") => {
                note = Some("No active TRAE personal subscription".into());
                note_detail = Some(ErrorDetail::new("quota.traeNoActiveSubscription"));
            }
            _ => {}
        }
    }

    // 3. Standard Codex-compatible rateLimits + multi-bucket rateLimitsByLimitId
    let rl = &resp["rateLimits"];
    push_snapshot_windows(&mut windows, rl, None);
    if let Some(map) = resp["rateLimitsByLimitId"].as_object() {
        let base_id = rl["limitId"].as_str();
        for (limit_id, snap) in map {
            if Some(limit_id.as_str()) == base_id {
                continue;
            }
            let prefix = non_empty_str(&snap["limitName"]).unwrap_or(limit_id.as_str());
            push_snapshot_windows(&mut windows, snap, Some(prefix));
        }
    }

    let email = non_empty_str(&account["email"])
        .or_else(|| non_empty_str(&account["displayName"]))
        .or_else(|| non_empty_str(&account["userId"]));
    let plan = non_empty_str(&account["accountKind"])
        .or_else(|| non_empty_str(&account["planType"]))
        .or_else(|| non_empty_str(&rl["planType"]));

    if windows.is_empty() && note.is_none() {
        note = Some("No quota information for this account".into());
        note_detail = Some(ErrorDetail::new("quota.noQuotaInfo"));
    }

    QuotaInfo {
        account: json!({ "email": email, "plan": plan }),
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
    fn trae_quota_parses_agent_plan_personal_float_and_rate_limits() {
        let acc = json!({
            "type": "trae",
            "email": "",
            "userId": "u-1",
            "displayName": "dev@example.com",
            "accountKind": "personal"
        });
        let resp = json!({
            "agentPlan": {
                "currentPeriod": { "quota": 1000.0, "used": 250.0, "resetsAt": 1793600000 },
                "addonRemainingAfp": 50.5
            },
            "personalPlan": {
                "type": "active",
                "remainingPercent": 72.5,
                "endsAt": 1794000000000i64
            },
            "rateLimits": {
                "planType": "pro",
                "primary": { "usedPercent": 15, "windowDurationMins": 300, "resetsAt": 1793177589 },
                "credits": { "balance": "$12.50", "hasCredits": true, "unlimited": false }
            }
        });

        let q = trae_quota(&acc, &resp);
        assert_eq!(q["account"]["email"], "dev@example.com");
        assert_eq!(q["account"]["plan"], "personal");
        let ws = q["windows"].as_array().unwrap();
        assert_eq!(ws.len(), 5);
        assert_eq!(ws[0]["labelKey"], "quota.traeAgentPlan");
        assert_eq!(ws[2]["usedPercent"], 27.5);
        assert_eq!(ws[2]["resetsAt"], 1794000000000i64);
    }

    #[test]
    fn scrub_probe_err_redacts_app_error_params_and_plain_errors_keeping_paths() {
        let mut env = BTreeMap::new();
        env.insert("TRAE_HOME".into(), "/profiles/p1".into());
        env.insert("TRAECLI_HOME".into(), "/profiles/p1".into());
        env.insert("TRAECLI_HOST".into(), "https://corp.trae.example".into());
        env.insert(
            "TRAECLI_PERSONAL_ACCESS_TOKEN".into(),
            "trae_pat_secret_abc".into(),
        );
        env.insert("TRAECLI_BYTECLOUD_JWT".into(), "jwt_secret_xyz".into());

        // AppError with nested JSON object in detail.params.
        let app_err: anyhow::Error = AppError::i18n(
            "quota.traeModelsFailed",
            "TRAE failed at https://corp.trae.example using trae_pat_secret_abc",
        )
        .param(
            "cause",
            json!({
                "raw": "token=trae_pat_secret_abc jwt=jwt_secret_xyz home=/profiles/p1",
                "nested": ["jwt_secret_xyz", "https://corp.trae.example"]
            }),
        )
        .into();

        let scrubbed = scrub_probe_err(app_err, &env);
        let app = scrubbed.downcast_ref::<AppError>().expect("AppError preserved");
        assert!(app.message.contains("https://corp.trae.example"));
        assert!(!app.message.contains("trae_pat_secret_abc"));
        let cause = &app.detail.as_ref().unwrap().params["cause"];
        let raw = cause["raw"].as_str().unwrap();
        assert!(raw.contains("/profiles/p1"));
        assert!(!raw.contains("trae_pat_secret_abc"));
        assert!(!raw.contains("jwt_secret_xyz"));
        assert_eq!(cause["nested"][0], "[REDACTED]");
        assert_eq!(cause["nested"][1], "https://corp.trae.example");

        // Plain anyhow error.
        let plain = anyhow::anyhow!(
            "connect https://corp.trae.example failed with trae_pat_secret_abc"
        );
        let scrubbed_plain = scrub_probe_err(plain, &env).to_string();
        assert!(scrubbed_plain.contains("https://corp.trae.example"));
        assert!(!scrubbed_plain.contains("trae_pat_secret_abc"));
        assert!(scrubbed_plain.contains("[REDACTED]"));
    }

    #[test]
    fn ensure_trae_home_exists_creates_both_trae_home_and_traecli_home() {
        let tmp = tempfile::tempdir().unwrap();
        let h1 = tmp.path().join("a-home");
        let h2 = tmp.path().join("b-cli-home");
        let mut penv = ProbeEnv::default();
        penv.env.insert("TRAE_HOME".into(), h1.display().to_string());
        penv.env
            .insert("TRAECLI_HOME".into(), h2.display().to_string());
        ensure_trae_home_exists(&penv);
        assert!(h1.is_dir());
        assert!(h2.is_dir());
    }
}
