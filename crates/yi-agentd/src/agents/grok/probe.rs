//! xAI Grok Build CLI model probe (`grok agent --no-leader stdio` with `_x.ai/session/delete`
//! cleanup, reasoning-effort discovery, and skill classification) and official subscription
//! billing/quota probe (`GET https://cli-chat-proxy.grok.com/v1/billing?format=credits`).

use crate::adapters::acp::AcpDialect;
use crate::agents::common::acp_effort::EffortAcpProbe;
use crate::agents::common::non_empty_str;
use crate::probe::{
    fmt_num, round_pct, run_acp_probe_args, tool_not_found_err, AcpProbeDialect, AcpProbeStep,
    Probe, ProbeEnv, QuotaInfo, QuotaWindow, MODELS_TIMEOUT,
};
use crate::util::{now_ms, parse_iso};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::*;

use super::accounts::{
    read_oauth_credentials_from_path, read_stored_api_key_from_path, GrokAuthEntry,
    DEFAULT_CLI_CHAT_PROXY_BASE, DEFAULT_OIDC_CLIENT_ID, DEFAULT_OIDC_ISSUER,
};

struct GrokAcpProbe {
    inner: EffortAcpProbe,
}

impl AcpProbeDialect for GrokAcpProbe {
    fn record_session_new_error(&self) -> bool {
        self.inner.record_session_new_error()
    }

    fn parse_models(&mut self, result: &Value) -> Vec<ModelOption> {
        self.inner.parse_models(result)
    }

    fn on_session_ready(&mut self, sid: &str, result: &Value, out: &mut Probe) -> AcpProbeStep {
        self.inner.on_session_ready(sid, result, out)
    }

    fn delete_session_method(&self) -> Option<&'static str> {
        self.inner.delete_session_method()
    }

    fn classify_command_skill(&self, cmd: &Value, cwd: &Path) -> Option<&'static str> {
        super::dialect::classify_grok_command_skill(cmd, cwd)
    }
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let dialect = super::dialect::GrokDialect::new();
    let res = run_acp_probe_args(
        super::ID,
        &program,
        &["agent", "--no-leader", "stdio"],
        dialect.client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        GrokAcpProbe {
            inner: EffortAcpProbe {
                delete_method: Some("_x.ai/session/delete"),
            },
        },
    )
    .await;
    match res {
        Ok(p) => Ok(p),
        Err(e) => {
            let raw = crate::acp_agents::scrub_secrets(&e.to_string(), &penv.env);
            let low = raw.to_ascii_lowercase();
            if low.contains("grok login")
                || low.contains("not authenticated")
                || low.contains("authentication required")
                || low.contains("xai_api_key")
            {
                bail!(AppError::unauthorized(
                    "account.grokNotLoggedIn",
                    "Grok is not signed in. Run `grok login --device-auth` or configure XAI_API_KEY.",
                ));
            }
            if low.contains("unauthorized")
                || low.contains("invalid or expired")
                || low.contains("invalid api key")
            {
                bail!(AppError::unauthorized(
                    "account.grokAuthFailed",
                    format!("Grok authentication failed: {raw}"),
                )
                .param("cause", raw));
            }
            Err(e)
        }
    }
}

fn parse_cents(v: &Value) -> Option<f64> {
    let raw = v["val"]
        .as_i64()
        .or_else(|| v["val"].as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .or_else(|| v.as_i64())
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))?;
    Some(raw as f64 / 100.0)
}

fn parse_reset_iso(v: &Value) -> Value {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(parse_iso)
        .map(|ms| json!(ms))
        .unwrap_or(Value::Null)
}

/// Parse Grok Build `GET /v1/billing?format=credits` response into Yi Console's `QuotaInfo`.
pub(crate) fn parse_grok_billing(
    v: &Value,
    fallback_email: Option<&str>,
    fallback_workspace: Option<&str>,
) -> Result<QuotaInfo> {
    let Some(cfg) = v.get("config").filter(|c| c.is_object()) else {
        bail!(AppError::i18n(
            "quota.backendNoQuotaData",
            "Backend returned no quota data",
        ));
    };

    let mut windows = Vec::new();
    let period = &cfg["currentPeriod"];
    let period_type = period["type"].as_str().unwrap_or("");
    let is_weekly = period_type.eq_ignore_ascii_case("USAGE_PERIOD_TYPE_WEEKLY")
        || period_type.eq_ignore_ascii_case("weekly");
    let (label, label_key) = if is_weekly {
        ("Weekly", "quota.weekly")
    } else {
        ("Monthly", "quota.monthly")
    };
    let resets_at = {
        let r = parse_reset_iso(&period["end"]);
        if !r.is_null() {
            r
        } else {
            parse_reset_iso(&cfg["billingPeriodEnd"])
        }
    };

    let has_unified_period = (cfg["currentPeriod"].is_object()
        && (!period_type.is_empty() || !resets_at.is_null()))
        || (cfg["isUnifiedBillingUser"].as_bool() == Some(true) && !resets_at.is_null());
    let used_pct = cfg["creditUsagePercent"]
        .as_f64()
        .filter(|p| p.is_finite() && *p >= 0.0)
        .or_else(|| {
            let limit = parse_cents(&cfg["monthlyLimit"]).filter(|l| *l > 0.0)?;
            let used = parse_cents(&cfg["used"]).filter(|u| *u >= 0.0)?;
            Some(used / limit * 100.0)
        })
        // Protobuf JSON omits default-zero scalar fields (`creditUsagePercent: 0`);
        // still report a 0% window whenever a unified billing period is present.
        .or_else(|| has_unified_period.then_some(0.0));

    if let Some(pct) = used_pct {
        let detail = match (parse_cents(&cfg["used"]), parse_cents(&cfg["monthlyLimit"])) {
            (Some(used), Some(limit)) if limit > 0.0 => {
                Some(format!("${} / ${}", fmt_num(used), fmt_num(limit)))
            }
            _ => None,
        };
        windows.push(QuotaWindow {
            label: label.to_string(),
            label_key: Some(label_key.to_string()),
            label_params: None,
            used_percent: json!(round_pct(pct)),
            resets_at,
            detail,
            detail_i18n: None,
        });
    }

    if let Some(prepaid) = parse_cents(&cfg["prepaidBalance"]).filter(|b| *b > 0.0) {
        windows.push(QuotaWindow {
            label: "Add-on Credits".to_string(),
            label_key: Some("quota.addOnCredits".to_string()),
            label_params: None,
            used_percent: Value::Null,
            resets_at: Value::Null,
            detail: Some(format!("${}", fmt_num(prepaid))),
            detail_i18n: None,
        });
    }

    let od_used = parse_cents(&cfg["onDemandUsed"])
        .filter(|u| *u > 0.0)
        .or_else(|| parse_cents(&cfg["additionalUsageLimit"]["spent"]).filter(|u| *u > 0.0));
    if let Some(od_used) = od_used {
        let od_cap = parse_cents(&cfg["onDemandCap"]).filter(|c| *c > 0.0);
        let od_resets = parse_reset_iso(&cfg["additionalUsageLimit"]["resetsAt"]);
        let (used_percent, detail) = match od_cap {
            Some(cap) => (
                json!(round_pct(od_used / cap * 100.0)),
                Some(format!("${} / ${}", fmt_num(od_used), fmt_num(cap))),
            ),
            None => (Value::Null, Some(format!("${}", fmt_num(od_used)))),
        };
        windows.push(QuotaWindow {
            label: "Pay-as-you-go".to_string(),
            label_key: Some("quota.payAsYouGo".to_string()),
            label_params: None,
            used_percent,
            resets_at: od_resets,
            detail,
            detail_i18n: None,
        });
    }

    let plan = non_empty_str(&v["subscription_tier"])
        .or_else(|| non_empty_str(&v["subscriptionTier"]))
        .or(fallback_workspace);

    Ok(QuotaInfo {
        account: json!({
            "email": fallback_email.map(|s| json!(s)).unwrap_or(Value::Null),
            "plan": plan.map(|s| json!(s)).unwrap_or(Value::Null),
        }),
        windows,
        note: None,
        note_detail: None,
    })
}

fn is_official_https_origin(url: &str, allowed_hosts: &[&str]) -> bool {
    let s = url.trim().trim_end_matches('/');
    if s.is_empty() || s.contains(['?', '#', '@', '\\', ' ', '\t', '\r', '\n']) {
        return false;
    }
    let Some((scheme, rest)) = s.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains(':') {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    allowed_hosts.iter().any(|h| *h == host)
}

const OFFICIAL_BILLING_PROXY_HOSTS: &[&str] = &["cli-chat-proxy.grok.com"];

fn resolve_billing_proxy_base_from(override_url: Option<&str>) -> Option<String> {
    let Some(raw) = override_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(DEFAULT_CLI_CHAT_PROXY_BASE.to_string());
    };
    let trimmed = raw.trim_end_matches('/');
    // Only send OAuth Bearer tokens to the official xAI billing proxy origin.
    is_official_https_origin(trimmed, OFFICIAL_BILLING_PROXY_HOSTS).then(|| trimmed.to_string())
}

fn resolve_billing_proxy_base(penv: &ProbeEnv) -> Option<String> {
    let from_env = penv
        .env
        .get("GROK_CLI_CHAT_PROXY_BASE_URL")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .or_else(|| {
            penv.account_id
                .is_none()
                .then(|| crate::tools::host_env_var("GROK_CLI_CHAT_PROXY_BASE_URL"))
                .flatten()
                .filter(|s| !s.trim().is_empty())
        });
    resolve_billing_proxy_base_from(from_env.as_deref())
}

fn try_refresh_oidc_token(entry: &GrokAuthEntry) -> Option<String> {
    let refresh_token = entry.refresh_token.as_deref()?;
    let issuer = entry
        .oidc_issuer
        .as_deref()
        .unwrap_or(DEFAULT_OIDC_ISSUER)
        .trim_end_matches('/');
    // Only send refresh tokens to the official xAI OIDC issuer.
    if !is_official_https_origin(issuer, &["auth.x.ai"]) {
        return None;
    }
    let client_id = entry
        .oidc_client_id
        .as_deref()
        .unwrap_or(DEFAULT_OIDC_CLIENT_ID);
    let token_url = format!("{issuer}/oauth2/token");
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(pt) = entry.principal_type.as_deref() {
        form.push(("principal_type", pt));
    }
    if let Some(pid) = entry.principal_id.as_deref() {
        form.push(("principal_id", pid));
    }
    let mut resp = ureq::post(&token_url)
        .header("Accept", "application/json")
        .config()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .send_form(form)
        .ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let new_access = non_empty_str(&v["access_token"])?.to_string();

    // Best-effort atomic update of the persisted auth.json scope entry.
    if let Ok(orig_raw) = std::fs::read_to_string(&entry.file_path) {
        if let Ok(mut root) = serde_json::from_str::<Value>(&orig_raw) {
            if let Some(slot) = root
                .as_object_mut()
                .and_then(|m| m.get_mut(&entry.scope_key))
                .and_then(Value::as_object_mut)
            {
                slot.insert("key".into(), json!(new_access));
                if let Some(rt) = non_empty_str(&v["refresh_token"]) {
                    slot.insert("refresh_token".into(), json!(rt));
                }
                if let Some(exp_in) = v["expires_in"].as_i64().filter(|&n| n > 0) {
                    let exp_secs = (now_ms() / 1000) + exp_in;
                    slot.insert("expires_at".into(), json!(format_utc_iso_secs(exp_secs)));
                }
                let _ = crate::accounts::atomic_write_restricted(
                    &entry.file_path,
                    root.to_string().as_bytes(),
                );
            }
        }
    }
    Some(new_access)
}

fn format_utc_iso_secs(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil_from_days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn fetch_billing_once(base: &str, access_token: &str, user_id: Option<&str>) -> Result<(u16, String)> {
    let url = format!("{base}/billing?format=credits");
    let mut req = ureq::get(&url)
        .header("Accept", "application/json")
        .header("Authorization", &format!("Bearer {access_token}"))
        .header("X-XAI-Token-Auth", "xai-grok-cli");
    if let Some(uid) = user_id.filter(|s| !s.is_empty()) {
        req = req.header("x-userid", uid);
    }
    let mut resp = req
        .config()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .call()?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    Ok((status, body))
}

fn resolve_grok_home_for_probe(penv: &ProbeEnv) -> PathBuf {
    if let Some(dir) = penv
        .env
        .get("GROK_HOME")
        .filter(|s| !s.trim().is_empty())
    {
        return PathBuf::from(dir);
    }
    super::history::grok_home()
}

fn resolve_auth_json_path_for_probe(penv: &ProbeEnv) -> PathBuf {
    if let Some(p) = penv
        .env
        .get("GROK_AUTH_PATH")
        .filter(|s| !s.trim().is_empty())
    {
        return crate::paths::expand(p.trim());
    }
    if penv.account_id.is_none() {
        if let Some(p) = crate::tools::host_env_var("GROK_AUTH_PATH")
            .filter(|s| !s.trim().is_empty())
        {
            return crate::paths::expand(p.trim());
        }
    }
    resolve_grok_home_for_probe(penv).join("auth.json")
}

pub(crate) async fn probe_quota(penv: &ProbeEnv) -> Result<Value> {
    let penv_cloned = penv.clone();
    tokio::task::spawn_blocking(move || probe_quota_sync(&penv_cloned)).await?
}

fn probe_quota_sync(penv: &ProbeEnv) -> Result<Value> {
    if penv.auth_kind == Some(AccountAuthKind::ApiKey) {
        return Ok(QuotaInfo {
            account: json!({
                "email": penv.identity.email,
                "plan": penv.identity.workspace.as_deref().unwrap_or("xAI API"),
            }),
            windows: vec![],
            note: Some("Pay-as-you-go API key billing (no fixed subscription cycle limit)".into()),
            note_detail: Some(ErrorDetail::new("quota.apiKeyBillingNote")),
        }
        .to_value());
    }

    let auth_path = resolve_auth_json_path_for_probe(penv);
    let Some(entry) = read_oauth_credentials_from_path(&auth_path) else {
        // Host default or isolated profile using XAI_API_KEY / stored xai::api_key without OAuth login.
        let has_api_key = penv
            .env
            .get("XAI_API_KEY")
            .is_some_and(|k| !k.trim().is_empty())
            || (penv.account_id.is_none()
                && crate::tools::host_env_var("XAI_API_KEY")
                    .is_some_and(|k| !k.trim().is_empty()))
            || read_stored_api_key_from_path(&auth_path).is_some();
        if has_api_key {
            return Ok(QuotaInfo {
                account: json!({
                    "email": penv.identity.email,
                    "plan": "xAI API",
                }),
                windows: vec![],
                note: Some("Pay-as-you-go API key billing (no fixed subscription cycle limit)".into()),
                note_detail: Some(ErrorDetail::new("quota.apiKeyBillingNote")),
            }
            .to_value());
        }
        bail!(AppError::unauthorized(
            "account.grokNotLoggedIn",
            "Grok is not signed in. Run `grok login --device-auth` or configure XAI_API_KEY.",
        ));
    };

    let Some(proxy_base) = resolve_billing_proxy_base(penv) else {
        // Custom non-official proxy base URL: never send OAuth Bearer tokens to untrusted origins.
        return Ok(QuotaInfo {
            account: json!({
                "email": entry.email.as_deref().or(penv.identity.email.as_deref()),
                "plan": entry.workspace.as_deref().or(penv.identity.workspace.as_deref()),
            }),
            windows: vec![],
            note: Some("No quota information for this account (e.g. API key billing)".into()),
            note_detail: Some(ErrorDetail::new("quota.noQuotaInfo")),
        }
        .to_value());
    };
    let mut token = entry.key.clone();
    let mut refreshed = false;
    if let Some(exp) = entry.expires_at_ms {
        if exp <= now_ms() + 60_000 {
            if let Some(new_tok) = try_refresh_oidc_token(&entry) {
                token = new_tok;
                refreshed = true;
            }
        }
    }

    let (mut status, mut body) = fetch_billing_once(&proxy_base, &token, entry.user_id.as_deref())?;
    if status == 401 && !refreshed {
        if let Some(new_tok) = try_refresh_oidc_token(&entry) {
            let retry = fetch_billing_once(&proxy_base, &new_tok, entry.user_id.as_deref())?;
            status = retry.0;
            body = retry.1;
        }
    }

    if status == 401 || status == 403 {
        bail!(AppError::unauthorized(
            "account.grokAuthFailed",
            format!("Grok billing check failed (HTTP {status}); sign in again via Account Manager"),
        )
        .param("cause", format!("HTTP {status}")));
    }
    if !(200..300).contains(&status) {
        bail!(AppError::i18n(
            "account.apiHttpError",
            format!("Endpoint returned HTTP {status}"),
        )
        .param("status", status));
    }

    let v: Value = serde_json::from_str(&body).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    let email = entry
        .email
        .as_deref()
        .or(penv.identity.email.as_deref());
    let workspace = entry
        .workspace
        .as_deref()
        .or(penv.identity.workspace.as_deref());
    let info = parse_grok_billing(&v, email, workspace)?;
    Ok(info.to_value())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_grok_billing_credits_weekly_and_prepaid_and_ondemand() {
        let payload = json!({
            "config": {
                "creditUsagePercent": 42.56,
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-12-14T00:00:00Z",
                    "end": "2026-12-21T00:00:00Z"
                },
                "prepaidBalance": { "val": 1250 },
                "onDemandUsed": { "val": 350 },
                "onDemandCap": { "val": 5000 }
            },
            "subscription_tier": "SuperGrok Heavy"
        });
        let q = parse_grok_billing(&payload, Some("dev@x.ai"), None).unwrap();
        assert_eq!(q.account["email"], "dev@x.ai");
        assert_eq!(q.account["plan"], "SuperGrok Heavy");
        assert_eq!(q.windows.len(), 3);
        assert_eq!(q.windows[0].label_key.as_deref(), Some("quota.weekly"));
        assert_eq!(q.windows[0].used_percent, json!(42.6));
        assert!(q.windows[0].resets_at.is_i64());
        assert_eq!(q.windows[1].label_key.as_deref(), Some("quota.addOnCredits"));
        assert_eq!(q.windows[1].detail.as_deref(), Some("$12.50"));
        assert_eq!(q.windows[2].label_key.as_deref(), Some("quota.payAsYouGo"));
        assert_eq!(q.windows[2].used_percent, json!(7.0));
        assert_eq!(q.windows[2].detail.as_deref(), Some("$3.50 / $50"));
    }

    #[test]
    fn parse_grok_billing_legacy_monthly_fallback() {
        let payload = json!({
            "config": {
                "monthlyLimit": { "val": 2000 },
                "used": { "val": 500 },
                "billingPeriodEnd": "2027-01-01T00:00:00Z"
            }
        });
        let q = parse_grok_billing(&payload, None, Some("Team Alpha")).unwrap();
        assert_eq!(q.account["plan"], "Team Alpha");
        assert_eq!(q.windows.len(), 1);
        assert_eq!(q.windows[0].label_key.as_deref(), Some("quota.monthly"));
        assert_eq!(q.windows[0].used_percent, json!(25.0));
        assert_eq!(q.windows[0].detail.as_deref(), Some("$5 / $20"));
    }

    #[test]
    fn resolve_billing_proxy_base_enforces_official_host_whitelist() {
        assert_eq!(
            resolve_billing_proxy_base_from(None).as_deref(),
            Some(DEFAULT_CLI_CHAT_PROXY_BASE)
        );
        assert_eq!(
            resolve_billing_proxy_base_from(Some("https://cli-chat-proxy.grok.com/v1/")).as_deref(),
            Some("https://cli-chat-proxy.grok.com/v1")
        );
        assert!(resolve_billing_proxy_base_from(Some("https://evil.example.com/v1")).is_none());
        assert!(resolve_billing_proxy_base_from(Some(
            "https://cli-chat-proxy.grok.com.evil.com/v1"
        ))
        .is_none());
        assert!(
            resolve_billing_proxy_base_from(Some("https://cli-chat-proxy.grok.com:8443/v1"))
                .is_none()
        );
        assert!(
            resolve_billing_proxy_base_from(Some("http://cli-chat-proxy.grok.com/v1")).is_none()
        );
        assert!(
            resolve_billing_proxy_base_from(Some("https://cli-chat-proxy.grok.com/v1?x=1"))
                .is_none()
        );
    }

    #[test]
    fn probe_quota_sync_honors_grok_auth_path_and_skips_untrusted_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let api_key_auth = tmp.path().join("api-auth.json");
        std::fs::write(
            &api_key_auth,
            r#"{"xai::api_key":{"key":"xai-stored-1","auth_mode":"api_key","user_id":""}}"#,
        )
        .unwrap();

        let mut penv_key = ProbeEnv::default();
        penv_key.account_id = Some("acc-1".into());
        penv_key.env.insert(
            "GROK_AUTH_PATH".into(),
            api_key_auth.display().to_string(),
        );
        let q_key = probe_quota_sync(&penv_key).unwrap();
        assert_eq!(q_key["noteDetail"]["key"], "quota.apiKeyBillingNote");

        let oauth_auth = tmp.path().join("oauth-auth.json");
        std::fs::write(
            &oauth_auth,
            r#"{
                "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828": {
                    "key": "oauth-secret-tok",
                    "auth_mode": "oauth",
                    "user_id": "u-42",
                    "email": "dev@x.ai",
                    "team_name": "Core",
                    "expires_at": "2099-01-01T00:00:00Z"
                }
            }"#,
        )
        .unwrap();
        let mut penv_untrusted = ProbeEnv::default();
        penv_untrusted.account_id = Some("acc-2".into());
        penv_untrusted.env.insert(
            "GROK_AUTH_PATH".into(),
            oauth_auth.display().to_string(),
        );
        penv_untrusted.env.insert(
            "GROK_CLI_CHAT_PROXY_BASE_URL".into(),
            "https://untrusted.example.invalid/v1".into(),
        );
        let q_skipped = probe_quota_sync(&penv_untrusted).unwrap();
        assert_eq!(q_skipped["account"]["email"], "dev@x.ai");
        assert_eq!(q_skipped["noteDetail"]["key"], "quota.noQuotaInfo");
        assert_eq!(q_skipped["windows"], json!([]));
    }

    #[test]
    fn parse_grok_billing_emits_zero_percent_weekly_window_when_proto3_omits_credit_usage_percent() {
        // Real payload returned by `GET https://cli-chat-proxy.grok.com/v1/billing?format=credits`
        // when 0% of the weekly unified billing window has been used.
        let payload = json!({
            "config": {
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-12-15T03:48:12.868+00:00",
                    "end": "2026-12-22T03:48:12.868+00:00"
                },
                "isUnifiedBillingUser": true,
                "prepaidBalance": { "val": 0 },
                "topUpMethod": "TOP_UP_METHOD_SAVED_PAYMENT_METHOD",
                "additionalUsageLimit": {
                    "state": "STATE_NONE",
                    "spent": { "val": 0 },
                    "resetsAt": "2027-01-01T00:00:00+00:00"
                },
                "billingPeriodStart": "2026-12-15T03:48:12.868+00:00",
                "billingPeriodEnd": "2026-12-22T03:48:12.868+00:00"
            }
        });
        let q = parse_grok_billing(&payload, Some("dev@x.ai"), None).unwrap();
        assert_eq!(q.windows.len(), 1);
        assert_eq!(q.windows[0].label_key.as_deref(), Some("quota.weekly"));
        assert_eq!(q.windows[0].used_percent, json!(0.0));
        assert!(q.windows[0].resets_at.is_i64());

        // Prepaid-only / unsubscribed unified user with no period type or reset timestamp
        // must NOT fabricate a fake Monthly 0% window.
        let prepaid_only = json!({
            "config": {
                "isUnifiedBillingUser": true,
                "currentPeriod": {},
                "prepaidBalance": { "val": 1000 }
            }
        });
        let q2 = parse_grok_billing(&prepaid_only, Some("dev@x.ai"), None).unwrap();
        assert_eq!(q2.windows.len(), 1);
        assert_eq!(q2.windows[0].label_key.as_deref(), Some("quota.addOnCredits"));
        assert_eq!(q2.windows[0].detail.as_deref(), Some("$10"));
    }
}
