//! Kimi Code CLI model probe (ACP with `session/delete` + effort discovery) and official
//! quota/balance probes:
//! - Kimi Code subscription / `sk-kimi-*`: `GET https://api.kimi.{com,ai}/coding/v1/{usages,me}`
//! - Moonshot Open Platform: `GET https://api.moonshot.{cn,ai}/v1/users/me/balance`

use crate::adapters::acp::AcpDialect;
use crate::agents::common::acp_effort::EffortAcpProbe;
use crate::agents::common::non_empty_str;
use crate::probe::{
    fmt_num, label_params_map, round_pct, run_acp_probe, tool_not_found_err, window_label, Probe,
    ProbeEnv, QuotaInfo, QuotaWindow, MODELS_TIMEOUT,
};
use crate::util::{now_ms, parse_iso};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::*;

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let dialect = super::dialect::KimiDialect::new();
    run_acp_probe(
        super::ID,
        &program,
        dialect.acp_arg(),
        dialect.client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        EffortAcpProbe {
            delete_method: Some("session/delete"),
        },
    )
    .await
}

fn parse_reset_iso(v: &Value) -> Value {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(parse_iso)
        .map(|ms| json!(ms))
        .unwrap_or(Value::Null)
}

fn format_membership_level(raw: Option<&str>) -> Option<String> {
    let s = raw.map(str::trim).filter(|s| !s.is_empty())?;
    let pretty = match s.to_ascii_uppercase().as_str() {
        "LEVEL_FREE" | "FREE" => "Kimi Free".to_string(),
        "LEVEL_BASIC" | "BASIC" => "Kimi Basic".to_string(),
        "LEVEL_INTERMEDIATE" | "INTERMEDIATE" | "PRO" => "Kimi Pro".to_string(),
        "LEVEL_ADVANCED" | "ADVANCED" => "Kimi Advanced".to_string(),
        "LEVEL_ULTRA" | "ULTRA" => "Kimi Ultra".to_string(),
        _ => s.trim_start_matches("LEVEL_").to_string(),
    };
    Some(pretty)
}

fn parse_ratio(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|r| r.is_finite() && *r >= 0.0)
}

/// Parse Kimi Code `GET /coding/v1/usages` response (supports both modern `usages.{limit_*}`
/// ratio pools and legacy `usage` + `limits[]` array format).
pub(crate) fn parse_kimi_code_usages(v: &Value, fallback_email: Option<&str>) -> QuotaInfo {
    let mut windows = Vec::new();

    if let Some(usages) = v["usages"].as_object() {
        let specs = [
            ("limit_5h", "5-hour", Some("quota.fiveHour")),
            ("limit_7d", "Weekly", Some("quota.weekly")),
            ("limit_month_code", "Monthly (Code)", Some("quota.kimiMonthCode")),
            ("limit_month_total", "Monthly (Total)", Some("quota.kimiMonthTotal")),
        ];
        for (key, label, label_key) in specs {
            let Some(entry) = usages.get(key).filter(|o| o.is_object()) else {
                continue;
            };
            let Some(ratio) = parse_ratio(&entry["used_ratio"])
                .or_else(|| parse_ratio(&entry["usedRatio"]))
            else {
                continue;
            };
            // `used_ratio` is always a 0..1+ fraction (e.g. 1.05 = 105% over-limit); multiply
            // unconditionally by 100 and let `round_pct` clamp to 0..=100.
            let pct = round_pct(ratio * 100.0);
            let resets_at = {
                let r = parse_reset_iso(&entry["reset_time"]);
                if !r.is_null() {
                    r
                } else {
                    parse_reset_iso(&entry["resetTime"])
                }
            };
            windows.push(QuotaWindow {
                label: label.to_string(),
                label_key: label_key.map(str::to_string),
                label_params: None,
                used_percent: json!(pct),
                resets_at,
                detail: None,
                detail_i18n: None,
            });
        }
    }

    // Legacy fallback: `limits[]` array + top-level `usage` object.
    if windows.is_empty() {
        for item in v["limits"].as_array().into_iter().flatten() {
            let d = &item["detail"];
            if !d.is_object() {
                continue;
            }
            let limit = d["limit"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| d["limit"].as_f64())
                .unwrap_or(0.0);
            let used = d["used"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .or_else(|| d["used"].as_f64())
                .unwrap_or(0.0);
            let dur = item["window"]["duration"].as_u64().unwrap_or(300);
            let unit = item["window"]["timeUnit"].as_str().unwrap_or("TIME_UNIT_MINUTE");
            let mins = match unit {
                "TIME_UNIT_HOUR" => dur.saturating_mul(60),
                "TIME_UNIT_DAY" => dur.saturating_mul(1440),
                _ => dur,
            };
            let (label, label_key, label_params) = window_label(mins);
            let used_percent = if limit > 0.0 {
                json!(round_pct(used / limit * 100.0))
            } else {
                Value::Null
            };
            windows.push(QuotaWindow {
                label,
                label_key: Some(label_key.to_string()),
                label_params,
                used_percent,
                resets_at: parse_reset_iso(&d["resetTime"]),
                detail: (limit > 0.0).then(|| format!("{} / {}", fmt_num(used), fmt_num(limit))),
                detail_i18n: None,
            });
        }
        if let Some(u_obj) = v["usage"].as_object() {
            let limit = u_obj
                .get("limit")
                .and_then(|x| x.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| x.as_f64()))
                .unwrap_or(0.0);
            let used = u_obj
                .get("used")
                .and_then(|x| x.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| x.as_f64()))
                .unwrap_or(0.0);
            if limit > 0.0 {
                windows.push(QuotaWindow {
                    label: "Monthly".to_string(),
                    label_key: Some("quota.monthly".to_string()),
                    label_params: None,
                    used_percent: json!(round_pct(used / limit * 100.0)),
                    resets_at: u_obj.get("resetTime").map(parse_reset_iso).unwrap_or(Value::Null),
                    detail: Some(format!("{} / {}", fmt_num(used), fmt_num(limit))),
                    detail_i18n: None,
                });
            }
        }
    }

    let plan = format_membership_level(non_empty_str(&v["user"]["membership"]["level"]));
    let email = non_empty_str(&v["user"]["email"])
        .or_else(|| non_empty_str(&v["user"]["name"]))
        .or(fallback_email);

    QuotaInfo {
        account: json!({
            "email": email.map(|s| json!(s)).unwrap_or(Value::Null),
            "plan": plan.map(|s| json!(s)).unwrap_or(Value::Null),
        }),
        windows,
        note: None,
        note_detail: None,
    }
}

/// Parse Moonshot Open Platform `GET /v1/users/me/balance` response.
pub(crate) fn parse_moonshot_balance(v: &Value, is_cn: bool) -> Result<QuotaInfo> {
    let Some(data) = v["data"].as_object() else {
        bail!(AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        ));
    };
    let Some(avail) = data.get("available_balance").and_then(Value::as_f64) else {
        bail!(AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        ));
    };
    let cash = data.get("cash_balance").and_then(Value::as_f64).unwrap_or(0.0);
    let voucher = data.get("voucher_balance").and_then(Value::as_f64).unwrap_or(0.0);
    let sym = if is_cn { "¥" } else { "$" };
    let detail = if voucher > 0.0 {
        format!(
            "{sym}{} (cash {sym}{}, voucher {sym}{})",
            fmt_num(avail),
            fmt_num(cash),
            fmt_num(voucher)
        )
    } else {
        format!("{sym}{}", fmt_num(avail))
    };
    Ok(QuotaInfo {
        account: json!({
            "email": Value::Null,
            "plan": "Moonshot Open Platform",
        }),
        windows: vec![QuotaWindow {
            label: "Balance".to_string(),
            label_key: Some("quota.balance".to_string()),
            label_params: label_params_map(&[]),
            used_percent: Value::Null,
            resets_at: Value::Null,
            detail: Some(detail),
            detail_i18n: None,
        }],
        note: None,
        note_detail: None,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OfficialKimiEndpoint {
    KimiCode { base: String, oauth_host: &'static str },
    Moonshot { base: String, is_cn: bool },
}

/// Strictly classify a base URL against official Kimi Code / Moonshot Open Platform HTTPS origins.
/// Rejects non-HTTPS schemes, userinfo (`@`), query/fragment, custom ports, and third-party relays
/// so Bearer tokens are never sent to arbitrary hosts.
pub(crate) fn classify_official_kimi_base(raw: &str) -> Option<OfficialKimiEndpoint> {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() || s.contains(['?', '#', '@', '\\', ' ', '\t', '\r', '\n']) {
        return None;
    }
    let (scheme, rest) = s.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{}", p.trim_end_matches('/'))),
        None => (rest, String::new()),
    };
    // Disallow explicit ports on official hosts.
    if authority.contains(':') {
        return None;
    }
    let host = authority.to_ascii_lowercase();
    match (host.as_str(), path.as_str()) {
        ("api.kimi.com", "/coding/v1") => Some(OfficialKimiEndpoint::KimiCode {
            base: "https://api.kimi.com/coding/v1".to_string(),
            oauth_host: "https://auth.kimi.com",
        }),
        ("api.kimi.ai", "/coding/v1") => Some(OfficialKimiEndpoint::KimiCode {
            base: "https://api.kimi.ai/coding/v1".to_string(),
            oauth_host: "https://auth.kimi.ai",
        }),
        ("api.moonshot.cn", "/v1") => Some(OfficialKimiEndpoint::Moonshot {
            base: "https://api.moonshot.cn/v1".to_string(),
            is_cn: true,
        }),
        ("api.moonshot.ai", "/v1") => Some(OfficialKimiEndpoint::Moonshot {
            base: "https://api.moonshot.ai/v1".to_string(),
            is_cn: false,
        }),
        _ => None,
    }
}

const KIMI_OAUTH_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";

fn try_refresh_oauth_token(
    cred: &super::accounts::KimiOAuthCred,
    oauth_host: &str,
) -> Option<String> {
    let refresh = cred.refresh_token.as_deref()?;
    let url = format!("{oauth_host}/api/oauth/token");
    let mut resp = ureq::post(&url)
        .header("Accept", "application/json")
        .config()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .send_form([
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", KIMI_OAUTH_CLIENT_ID),
        ])
        .ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let new_tok = non_empty_str(&v["access_token"])?.to_string();
    // Best-effort persist refreshed token back into the isolated credential file.
    if let Ok(orig_raw) = std::fs::read_to_string(&cred.file_path) {
        if let Ok(mut orig) = serde_json::from_str::<Value>(&orig_raw) {
            if let Some(obj) = orig.as_object_mut() {
                obj.insert("access_token".into(), json!(new_tok));
                if let Some(rt) = non_empty_str(&v["refresh_token"]) {
                    obj.insert("refresh_token".into(), json!(rt));
                }
                if let Some(exp_in) = v["expires_in"].as_i64().filter(|&n| n > 0) {
                    obj.insert("expires_at".into(), json!((now_ms() / 1000) + exp_in));
                }
                let _ = crate::accounts::atomic_write_restricted(
                    &cred.file_path,
                    orig.to_string().as_bytes(),
                );
            }
        }
    }
    Some(new_tok)
}

fn parse_kimi_me_fields(v: &Value) -> (Option<String>, Option<String>) {
    let user = if v["user"].is_object() {
        &v["user"]
    } else if v["data"].is_object() {
        &v["data"]
    } else {
        v
    };
    let email = non_empty_str(&user["email"])
        .or_else(|| non_empty_str(&user["username"]))
        .or_else(|| non_empty_str(&user["nickname"]))
        .or_else(|| non_empty_str(&user["name"]))
        .or_else(|| non_empty_str(&v["email"]))
        .or_else(|| non_empty_str(&v["username"]))
        .or_else(|| non_empty_str(&v["nickname"]))
        .or_else(|| non_empty_str(&v["name"]))
        .map(str::to_string);
    let plan = format_membership_level(
        non_empty_str(&user["user_level_name"])
            .or_else(|| non_empty_str(&user["membership"]["level"]))
            .or_else(|| non_empty_str(&user["level"]))
            .or_else(|| non_empty_str(&v["user_level_name"]))
            .or_else(|| non_empty_str(&v["membership"]["level"]))
            .or_else(|| non_empty_str(&v["level"])),
    );
    (email, plan)
}

fn fetch_kimi_me_best_effort(base: &str, token: &str) -> (Option<String>, Option<String>) {
    let url = format!("{base}/me");
    let Ok(mut resp) = ureq::get(&url)
        .header("Accept", "application/json")
        .header("Authorization", &format!("Bearer {token}"))
        .config()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(8)))
        .build()
        .call()
    else {
        return (None, None);
    };
    if !(200..300).contains(&resp.status().as_u16()) {
        return (None, None);
    }
    let Ok(body) = resp.body_mut().read_to_string() else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&body) else {
        return (None, None);
    };
    parse_kimi_me_fields(&v)
}

struct KimiQuotaAuth {
    token: String,
    base_url: Option<String>,
    identity: Option<String>,
    oauth_cred: Option<super::accounts::KimiOAuthCred>,
}

fn resolve_kimi_quota_auth<F>(
    penv: &ProbeEnv,
    is_host_default: bool,
    kimi_home: &Path,
    legacy_home: &Path,
    host_env: F,
) -> Result<KimiQuotaAuth>
where
    F: Fn(&str) -> Option<String>,
{
    let mut oauth_cred: Option<super::accounts::KimiOAuthCred> = None;
    let (token, base_url, identity) = if let Some(key) = penv
        .env
        .get("KIMI_API_KEY")
        .filter(|s| !s.trim().is_empty())
    {
        let base = penv
            .env
            .get("KIMI_CODE_BASE_URL")
            .or_else(|| penv.env.get("KIMI_BASE_URL"))
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .or_else(|| super::accounts::read_config_base_url(&kimi_home.join("config.toml")));
        (key.trim().to_string(), base, penv.identity.email.clone())
    } else if is_host_default
        && host_env("KIMI_API_KEY")
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        // Match `kimi` CLI and `probe_native_status`/`capture_host` priority:
        // host `KIMI_API_KEY` overrides local OAuth and `config.toml`, and only pairs with
        // env base-URL overrides or key-prefix default routing (never stale `config.toml`).
        let key = host_env("KIMI_API_KEY")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let base = host_env("KIMI_CODE_BASE_URL")
            .or_else(|| host_env("KIMI_BASE_URL"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        (key, base, penv.identity.email.clone())
    } else if let Some(cred) = super::accounts::read_oauth_credentials(kimi_home) {
        let tok = cred.access_token.clone();
        let base = cred.base_url.clone();
        let ident = cred.identity.clone().or_else(|| penv.identity.email.clone());
        oauth_cred = Some(cred);
        (tok, base, ident)
    } else if let Some((tok, base, ident)) = super::accounts::read_home_auth(kimi_home) {
        (tok, base, ident.or_else(|| penv.identity.email.clone()))
    } else if is_host_default {
        if let Some(cred) = super::accounts::read_oauth_credentials(legacy_home) {
            let tok = cred.access_token.clone();
            let base = cred.base_url.clone();
            let ident = cred.identity.clone().or_else(|| penv.identity.email.clone());
            oauth_cred = Some(cred);
            (tok, base, ident)
        } else if let Some((tok, base, ident)) = super::accounts::read_home_auth(legacy_home) {
            (tok, base, ident.or_else(|| penv.identity.email.clone()))
        } else {
            bail!(AppError::unauthorized(
                "account.kimiNotLoggedIn",
                "Kimi Code is not signed in; run `kimi login` or sign in via Account Manager",
            ));
        }
    } else {
        bail!(AppError::unauthorized(
            "account.kimiNotLoggedIn",
            "Kimi Code is not signed in; run `kimi login` or sign in via Account Manager",
        ));
    };

    Ok(KimiQuotaAuth {
        token,
        base_url,
        identity,
        oauth_cred,
    })
}

fn fetch_kimi_quota_blocking(penv: &ProbeEnv) -> Result<Value> {
    let explicit_home = penv
        .env
        .get("KIMI_CODE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let is_host_default = explicit_home.is_none() && penv.auth_kind.is_none();
    let kimi_home = explicit_home.unwrap_or_else(super::history::kimi_home);
    let legacy_home = crate::paths::home().join(".kimi");

    let resolved = resolve_kimi_quota_auth(
        penv,
        is_host_default,
        &kimi_home,
        &legacy_home,
        crate::tools::host_env_var,
    )?;
    let mut token = resolved.token;
    let base_url = resolved.base_url;
    let identity = resolved.identity;
    let oauth_cred = resolved.oauth_cred;

    let effective_base = base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .unwrap_or_else(|| {
            if oauth_cred.is_some() || token.starts_with("sk-kimi-") {
                if oauth_cred.as_ref().is_some_and(|c| c.is_global) {
                    super::accounts::KIMI_GLOBAL_CODING_BASE
                } else {
                    super::accounts::KIMI_CN_CODING_BASE
                }
            } else {
                "https://api.moonshot.cn/v1"
            }
        });

    let Some(endpoint_kind) = classify_official_kimi_base(effective_base) else {
        // Custom relay/proxy base URL: never send Bearer tokens to non-official origins.
        return Ok(crate::probe::api_key_quota(super::ID, penv));
    };

    // Proactively refresh expired OAuth access token if refresh_token is available.
    // Mark attempted BEFORE calling so even a failed/timed-out refresh is not immediately retried on 401.
    let mut already_refreshed = false;
    if let (Some(ref cred), OfficialKimiEndpoint::KimiCode { oauth_host, .. }) =
        (&oauth_cred, &endpoint_kind)
    {
        if cred
            .expires_at_ms
            .is_some_and(|exp| exp <= now_ms() + 60_000)
        {
            already_refreshed = true;
            if let Some(refreshed) = try_refresh_oauth_token(cred, oauth_host) {
                token = refreshed;
            }
        }
    }

    let call_endpoint = |tok: &str| -> Result<(u16, String)> {
        let url = match &endpoint_kind {
            OfficialKimiEndpoint::KimiCode { base, .. } => format!("{base}/usages"),
            OfficialKimiEndpoint::Moonshot { base, .. } => format!("{base}/users/me/balance"),
        };
        let mut resp = ureq::get(&url)
            .header("Accept", "application/json")
            .header("Authorization", &format!("Bearer {tok}"))
            .config()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(12)))
            .build()
            .call()?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        Ok((status, body))
    };

    let (mut status, mut body) = call_endpoint(&token)?;
    // Retry once after OAuth token refresh on 401 (only if we have not already rotated the refresh token).
    if status == 401 && !already_refreshed {
        if let (Some(ref cred), OfficialKimiEndpoint::KimiCode { oauth_host, .. }) =
            (&oauth_cred, &endpoint_kind)
        {
            if let Some(refreshed) = try_refresh_oauth_token(cred, oauth_host) {
                token = refreshed;
                let res = call_endpoint(&token)?;
                status = res.0;
                body = res.1;
            }
        }
    }

    if status == 401 || status == 403 {
        bail!(AppError::unauthorized(
            "quota.kimiUnauthorized",
            "Kimi Code authentication expired or rejected; sign in again",
        ));
    }
    if !(200..300).contains(&status) {
        bail!("Kimi quota endpoint returned HTTP {status}");
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    let mut info = match &endpoint_kind {
        OfficialKimiEndpoint::KimiCode { base, .. } => {
            let mut q = parse_kimi_code_usages(&v, identity.as_deref());
            if q.account["email"].is_null() || q.account["plan"].is_null() {
                let (me_email, me_plan) = fetch_kimi_me_best_effort(base, &token);
                if q.account["email"].is_null() {
                    if let Some(e) = me_email {
                        q.account["email"] = json!(e);
                    }
                }
                if q.account["plan"].is_null() {
                    if let Some(p) = me_plan {
                        q.account["plan"] = json!(p);
                    }
                }
            }
            q
        }
        OfficialKimiEndpoint::Moonshot { is_cn, .. } => parse_moonshot_balance(&v, *is_cn)?,
    };
    if info.account["email"].is_null() {
        if let Some(id) = identity {
            info.account["email"] = json!(id);
        }
    }
    Ok(info.to_value())
}

pub(crate) async fn probe_quota(penv: &ProbeEnv) -> Result<Value> {
    let penv_owned = penv.clone();
    tokio::task::spawn_blocking(move || fetch_kimi_quota_blocking(&penv_owned)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modern_kimi_code_ratio_pools_including_over_limit() {
        let v = json!({
            "user": { "membership": { "level": "LEVEL_ADVANCED" }, "email": "dev@kimi.test" },
            "usages": {
                "limit_5h": { "used_ratio": 0.2812, "reset_time": "2026-12-17T05:49:16Z" },
                "limit_month_code": { "used_ratio": "1.05", "reset_time": "2027-01-01T00:00:00Z" },
                "limit_month_total": { "used_ratio": 0.7723, "reset_time": "2027-01-01T00:00:00Z" }
            }
        });
        let q = parse_kimi_code_usages(&v, None);
        assert_eq!(q.account["plan"], json!("Kimi Advanced"));
        assert_eq!(q.account["email"], json!("dev@kimi.test"));
        assert_eq!(q.windows.len(), 3);
        assert_eq!(q.windows[0].used_percent, json!(28.1));
        assert_eq!(q.windows[1].used_percent, json!(100.0));
        assert_eq!(q.windows[2].used_percent, json!(77.2));
    }

    #[test]
    fn parses_moonshot_balance_and_rejects_missing_data() {
        let v = json!({ "data": { "available_balance": 42.5, "cash_balance": 30.0, "voucher_balance": 12.5 } });
        let q = parse_moonshot_balance(&v, true).unwrap();
        assert_eq!(q.windows.len(), 1);
        assert!(q.windows[0].detail.as_deref().unwrap().contains("¥42.50"));
        assert!(parse_moonshot_balance(&json!({"error": "oops"}), true).is_err());
    }

    #[test]
    fn strictly_classifies_official_kimi_and_rejects_ssrf_bypasses() {
        assert!(matches!(
            classify_official_kimi_base("https://api.kimi.com/coding/v1/"),
            Some(OfficialKimiEndpoint::KimiCode { .. })
        ));
        assert!(matches!(
            classify_official_kimi_base("https://api.moonshot.ai/v1"),
            Some(OfficialKimiEndpoint::Moonshot { is_cn: false, .. })
        ));
        assert!(classify_official_kimi_base("http://127.0.0.1/api.kimi.com/coding/v1").is_none());
        assert!(classify_official_kimi_base("https://evil.com/api.kimi.com/coding/v1").is_none());
        assert!(classify_official_kimi_base("https://api.kimi.com@evil.com/coding/v1").is_none());
        assert!(classify_official_kimi_base("https://api.kimi.com:8443/coding/v1").is_none());
    }

    #[test]
    fn parses_kimi_v2_me_top_level_fields() {
        let v = json!({
            "username": "kimi_dev",
            "nickname": "Kimi Dev",
            "user_level_name": "LEVEL_INTERMEDIATE"
        });
        let (email, plan) = parse_kimi_me_fields(&v);
        assert_eq!(email.as_deref(), Some("kimi_dev"));
        assert_eq!(plan.as_deref(), Some("Kimi Pro"));
    }

    #[test]
    fn host_default_quota_prioritizes_env_api_key_and_ignores_stale_config_base_url() {
        let tmp = tempfile::tempdir().unwrap();
        let kimi_home = tmp.path().join(".kimi-code");
        let legacy_home = tmp.path().join(".kimi");
        let creds = kimi_home.join("credentials");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::write(
            creds.join("kimi-code.json"),
            r#"{"access_token":"oauth-tok","region":"mainland-cn"}"#,
        )
        .unwrap();
        std::fs::write(
            kimi_home.join("config.toml"),
            "[providers.kimi_code]\nbase_url = \"https://api.kimi.com/coding/v1\"\napi_key = \"sk-kimi-stale\"\n",
        )
        .unwrap();

        let resolved = resolve_kimi_quota_auth(
            &ProbeEnv::default(),
            true,
            &kimi_home,
            &legacy_home,
            |k| match k {
                "KIMI_API_KEY" => Some("sk-moonshot-open".into()),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(resolved.token, "sk-moonshot-open");
        assert!(resolved.oauth_cred.is_none());
        assert!(resolved.base_url.is_none());

        // Explicit env base URL still applies when set alongside KIMI_API_KEY.
        let with_env_base = resolve_kimi_quota_auth(
            &ProbeEnv::default(),
            true,
            &kimi_home,
            &legacy_home,
            |k| match k {
                "KIMI_API_KEY" => Some("sk-moonshot-open".into()),
                "KIMI_BASE_URL" => Some("https://api.moonshot.ai/v1".into()),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(
            with_env_base.base_url.as_deref(),
            Some("https://api.moonshot.ai/v1")
        );

        // Without KIMI_API_KEY in host env, falls back to local OAuth.
        let fallback_oauth = resolve_kimi_quota_auth(
            &ProbeEnv::default(),
            true,
            &kimi_home,
            &legacy_home,
            |_| None,
        )
        .unwrap();
        assert_eq!(fallback_oauth.token, "oauth-tok");
        assert!(fallback_oauth.oauth_cred.is_some());
    }
}
