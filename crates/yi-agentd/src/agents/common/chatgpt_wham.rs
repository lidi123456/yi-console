//! Shared OpenAI / ChatGPT OAuth Wham subscription quota client and parser.
//! Reused by multi-provider agents that support ChatGPT OAuth credentials (OpenCode, Pi).

use crate::probe::{label_params_map, round_pct, window_label, QuotaWindow};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::time::Duration;
use yi_proto::AppError;

pub(crate) const CHATGPT_LOGIN_EXPIRED: &str =
    "ChatGPT login expired (token expired and cannot be refreshed); click Re-login";
pub(crate) const CHATGPT_LOGIN_EXPIRED_KEY: &str = "account.chatgptLoginExpired";

#[derive(Debug, Default)]
pub(crate) struct UsageSlice {
    pub(crate) windows: Vec<QuotaWindow>,
    pub(crate) plan: Option<String>,
    pub(crate) identity: Option<String>,
}

/// Extract optional `(chatgpt_account_id, email)` from an OpenAI OAuth JWT payload without logging secrets.
pub(crate) fn decode_jwt_chatgpt_claims(jwt: &str) -> (Option<String>, Option<String>) {
    use base64::Engine;
    let mut parts = jwt.split('.');
    let _header = parts.next();
    let Some(payload_b64) = parts.next() else {
        return (None, None);
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
    else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    let account_id = v["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let email = v["https://api.openai.com/profile"]["email"]
        .as_str()
        .or_else(|| v["email"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (account_id, email)
}

pub(crate) fn format_chatgpt_plan(plan_type: Option<&str>) -> Option<String> {
    let raw = plan_type.map(str::trim).filter(|s| !s.is_empty())?;
    let pretty = match raw.to_ascii_lowercase().as_str() {
        "plus" => "ChatGPT Plus".to_string(),
        "pro" => "ChatGPT Pro".to_string(),
        "team" => "ChatGPT Team".to_string(),
        "enterprise" => "ChatGPT Enterprise".to_string(),
        "free" => "ChatGPT Free".to_string(),
        _ => format!("ChatGPT {raw}"),
    };
    Some(pretty)
}

/// Parse ChatGPT `GET /backend-api/wham/usage` response into quota windows.
pub(crate) fn parse_chatgpt_wham_usage(v: &Value, fallback_email: Option<&str>) -> UsageSlice {
    let mut out = UsageSlice::default();
    if !v.is_object() {
        return out;
    }
    let rl = &v["rate_limit"];
    for key in ["primary_window", "secondary_window"] {
        let Some(w) = rl.get(key).filter(|o| o.is_object()) else {
            continue;
        };
        let secs = w["limit_window_seconds"].as_u64().unwrap_or(0);
        let mins = secs.div_ceil(60);
        let (label, label_key, label_params) = match mins {
            300 => (
                "ChatGPT 5-hour".to_string(),
                Some("quota.groupFiveHour".to_string()),
                label_params_map(&[("group", json!("ChatGPT"))]),
            ),
            10080 => (
                "ChatGPT Weekly".to_string(),
                Some("quota.groupWeekly".to_string()),
                label_params_map(&[("group", json!("ChatGPT"))]),
            ),
            m if m > 0 => {
                let (wlbl, _, _) = window_label(m);
                (format!("ChatGPT {wlbl}"), None, None)
            }
            _ => (
                if key == "primary_window" {
                    "ChatGPT 5-hour".to_string()
                } else {
                    "ChatGPT Weekly".to_string()
                },
                Some(if key == "primary_window" {
                    "quota.groupFiveHour".to_string()
                } else {
                    "quota.groupWeekly".to_string()
                }),
                label_params_map(&[("group", json!("ChatGPT"))]),
            ),
        };
        let used_percent = w["used_percent"]
            .as_f64()
            .map(round_pct)
            .map(|p| json!(p))
            .unwrap_or(Value::Null);
        let resets_at = w["reset_at"]
            .as_i64()
            .filter(|&n| n > 0)
            .map(|n| json!(if n > 1_000_000_000_000 { n } else { n * 1000 }))
            .unwrap_or(Value::Null);
        out.windows.push(QuotaWindow {
            label,
            label_key,
            label_params,
            used_percent,
            resets_at,
            detail: None,
            detail_i18n: None,
        });
    }
    out.plan = format_chatgpt_plan(v["plan_type"].as_str())
        .or_else(|| (!out.windows.is_empty()).then(|| "ChatGPT".to_string()));
    out.identity = v["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| fallback_email.map(str::trim).filter(|s| !s.is_empty()))
        .map(str::to_string);
    out
}

pub(crate) fn fetch_chatgpt_wham_usage(
    oauth: &crate::provider_auth::ActiveOAuthToken,
) -> Result<UsageSlice> {
    let (jwt_acct, jwt_email) = decode_jwt_chatgpt_claims(&oauth.access);
    let account_id = oauth.account_id.as_deref().or(jwt_acct.as_deref());
    let mut req = ureq::get("https://chatgpt.com/backend-api/wham/usage")
        .header("Accept", "application/json")
        .header("User-Agent", "opencode/2.5.1")
        .header("Authorization", &format!("Bearer {}", oauth.access));
    if let Some(aid) = account_id.filter(|s| !s.is_empty()) {
        req = req.header("ChatGPT-Account-Id", aid);
    }
    let mut resp = req
        .config()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .call()?;
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        bail!(AppError::unauthorized(
            CHATGPT_LOGIN_EXPIRED_KEY,
            CHATGPT_LOGIN_EXPIRED,
        ));
    }
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        bail!("ChatGPT usage endpoint returned HTTP {status}");
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    Ok(parse_chatgpt_wham_usage(&v, jwt_email.as_deref()))
}
