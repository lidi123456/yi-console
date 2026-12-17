//! Shared GitHub Copilot quota parser & HTTP fallback client.
//!
//! Consumed by the built-in GitHub Copilot agent (headless SDK RPC responses)
//! and multi-provider agents that support GitHub Copilot OAuth credentials.

use crate::agents::common::chatgpt_wham::UsageSlice;
use crate::probe::{fmt_num, round_pct, QuotaWindow};
use crate::util::parse_iso;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::time::Duration;
use yi_proto::{AppError, ErrorDetail};

fn format_copilot_plan(plan: Option<&str>, sku: Option<&str>) -> Option<String> {
    if let Some(s) = sku.map(str::trim).filter(|s| !s.is_empty()) {
        let low = s.to_ascii_lowercase();
        if low.contains("free_limited") {
            return Some("Copilot Free".to_string());
        }
        if low.contains("pro_plus") || low.contains("pro+") {
            return Some("Copilot Pro+".to_string());
        }
    }
    let raw = plan.map(str::trim).filter(|s| !s.is_empty())?;
    let pretty = match raw.to_ascii_lowercase().as_str() {
        "free" | "free_limited_copilot" => "Copilot Free".to_string(),
        "individual" | "pro" => "Copilot Pro".to_string(),
        "individual_pro" | "pro_plus" | "pro+" => "Copilot Pro+".to_string(),
        "business" => "Copilot Business".to_string(),
        "enterprise" => "Copilot Enterprise".to_string(),
        _ => format!("Copilot {raw}"),
    };
    Some(pretty)
}

fn parse_reset_ms(v: &Value) -> Value {
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(ms) = parse_iso(s) {
            return json!(ms);
        }
        // Date-only format like "2027-01-01"
        if s.len() == 10 && s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(7) == Some(&b'-')
        {
            if let Some(ms) = parse_iso(&format!("{s}T00:00:00Z")) {
                return json!(ms);
            }
        }
    }
    if let Some(n) = v.as_i64().filter(|&n| n > 0) {
        return json!(if n > 1_000_000_000_000 { n } else { n * 1000 });
    }
    Value::Null
}

fn parse_one_snapshot(key: &str, snap: &Value, default_reset: &Value) -> Option<(QuotaWindow, bool)> {
    if !snap.is_object() {
        return None;
    }
    let unlimited = snap["isUnlimitedEntitlement"]
        .as_bool()
        .or_else(|| snap["unlimited"].as_bool())
        .unwrap_or(false);
    let has_quota = snap["hasQuota"]
        .as_bool()
        .or_else(|| snap["has_quota"].as_bool());
    let entitlement = snap["entitlementRequests"]
        .as_f64()
        .or_else(|| snap["entitlement"].as_f64())
        .unwrap_or(0.0);

    // Skip inactive meters (e.g. Free tier reports premium_interactions with hasQuota=false, entitlement=0).
    if has_quota == Some(false) && !unlimited && entitlement <= 0.0 {
        return None;
    }

    let remaining_pct = snap["remainingPercentage"]
        .as_f64()
        .or_else(|| snap["percent_remaining"].as_f64());
    // Skip empty placeholder quota entries that carry no limit, percentage, or unlimited entitlement.
    if !unlimited && entitlement <= 0.0 && remaining_pct.is_none() {
        return None;
    }
    let used = snap["usedRequests"]
        .as_f64()
        .map(|u| u.max(0.0))
        .or_else(|| {
            let rem = snap["remaining"]
                .as_f64()
                .or_else(|| snap["quota_remaining"].as_f64())?;
            if entitlement > 0.0 {
                Some((entitlement - rem).max(0.0))
            } else {
                None
            }
        });
    let overage = snap["overage"]
        .as_f64()
        .or_else(|| snap["overage_count"].as_f64())
        .unwrap_or(0.0);
    let token_billing = snap["tokenBasedBilling"]
        .as_bool()
        .or_else(|| snap["token_based_billing"].as_bool())
        .unwrap_or(false);

    let (label, label_key) = match key {
        "premium_interactions" => (
            if token_billing {
                "AI Credits".to_string()
            } else {
                "Premium Requests".to_string()
            },
            Some(if token_billing {
                "quota.copilotAiCredits".to_string()
            } else {
                "quota.copilotPremium".to_string()
            }),
        ),
        "chat" => ("Chat".to_string(), Some("quota.copilotChat".to_string())),
        "completions" => (
            "Completions".to_string(),
            Some("quota.copilotCompletions".to_string()),
        ),
        other => (other.replace('_', " "), None),
    };

    let used_percent = if unlimited {
        json!(0.0)
    } else if let Some(rem) = remaining_pct {
        json!(round_pct(100.0 - rem))
    } else if entitlement > 0.0 {
        if let Some(u) = used {
            json!(round_pct(u / entitlement * 100.0))
        } else {
            Value::Null
        }
    } else {
        Value::Null
    };

    let resets_at = {
        let r = parse_reset_ms(&snap["resetDate"]);
        if !r.is_null() {
            r
        } else {
            let r2 = parse_reset_ms(&snap["quota_reset_date"]);
            if !r2.is_null() {
                r2
            } else {
                default_reset.clone()
            }
        }
    };

    let (detail, detail_i18n) = if unlimited {
        (
            Some("Unlimited".to_string()),
            Some(ErrorDetail::new("quota.unlimited")),
        )
    } else if entitlement > 0.0 {
        let u = used
            .unwrap_or_else(|| {
                remaining_pct
                    .map(|r| (entitlement * (100.0 - r) / 100.0).max(0.0))
                    .unwrap_or(0.0)
            })
            .max(0.0);
        let unit = if key == "premium_interactions" && token_billing {
            " AIC"
        } else {
            ""
        };
        let d = if overage > 0.0 {
            format!(
                "{} / {}{} (+{} overage)",
                fmt_num(u),
                fmt_num(entitlement),
                unit,
                fmt_num(overage)
            )
        } else {
            format!("{} / {}{}", fmt_num(u), fmt_num(entitlement), unit)
        };
        (Some(d), None)
    } else {
        (None, None)
    };

    Some((
        QuotaWindow {
            label,
            label_key,
            label_params: None,
            used_percent,
            resets_at,
            detail,
            detail_i18n,
        },
        unlimited,
    ))
}

/// Parse GitHub Copilot quota snapshots (works for both headless RPC `quotaSnapshots`
/// and `/copilot_internal/user` `quota_snapshots`).
pub(crate) fn parse_copilot_quota_snapshots(
    snapshots: &Value,
    plan: Option<&str>,
    sku: Option<&str>,
    login: Option<&str>,
    default_reset_raw: Option<&Value>,
) -> UsageSlice {
    let mut out = UsageSlice::default();
    let default_reset = default_reset_raw
        .map(parse_reset_ms)
        .unwrap_or(Value::Null);

    if let Some(obj) = snapshots.as_object() {
        // Stable display order: premium/AI credits first, then chat, then completions, then any extra meters.
        let ordered = ["premium_interactions", "chat", "completions"];
        let mut emitted = std::collections::HashSet::new();
        let mut parsed: Vec<(QuotaWindow, bool)> = Vec::new();
        for key in ordered {
            if let Some(snap) = obj.get(key) {
                emitted.insert(key);
                if let Some(item) = parse_one_snapshot(key, snap, &default_reset) {
                    parsed.push(item);
                }
            }
        }
        for (key, snap) in obj {
            if emitted.contains(key.as_str()) {
                continue;
            }
            if let Some(item) = parse_one_snapshot(key, snap, &default_reset) {
                parsed.push(item);
            }
        }
        // If there are limited windows AND unlimited windows, keep limited meters prioritized.
        let has_limited = parsed.iter().any(|(_, is_unlim)| !*is_unlim);
        if has_limited {
            parsed.retain(|(w, is_unlim)| {
                !*is_unlim
                    || w.label_key.as_deref() == Some("quota.copilotPremium")
                    || w.label_key.as_deref() == Some("quota.copilotAiCredits")
            });
        }
        out.windows = parsed.into_iter().map(|(w, _)| w).collect();
    }

    out.plan = format_copilot_plan(plan, sku);
    out.identity = login
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    out
}

/// Parse `GET /copilot_internal/user` JSON body into `UsageSlice`.
pub(crate) fn parse_copilot_user_response(v: &Value) -> UsageSlice {
    let snaps = if v["quota_snapshots"].is_object() {
        &v["quota_snapshots"]
    } else {
        &v["quotaSnapshots"]
    };
    let default_reset = v
        .get("quota_reset_date_utc")
        .or_else(|| v.get("quota_reset_date"));
    parse_copilot_quota_snapshots(
        snaps,
        v["copilot_plan"].as_str(),
        v["access_type_sku"].as_str(),
        v["login"].as_str(),
        default_reset,
    )
}

/// Validate and normalize an optional GitHub Enterprise host into a bare DNS hostname.
/// Rejects path/query/fragment/userinfo/port characters, IP literals, localhost, and `.local`.
pub(crate) fn sanitize_github_host(raw: &str) -> Result<String> {
    let mut s = raw.trim();
    if let Some((scheme, rest)) = s.split_once("://") {
        if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
            bail!("Unsupported GitHub host scheme: {scheme}");
        }
        s = rest;
    }
    let s = s.trim_end_matches('/');
    if s.is_empty()
        || s.len() > 253
        || s.contains(['/', '?', '#', '@', ':', '\\', ' ', '\t', '\r', '\n'])
        || s.chars().any(|c| c.is_control())
    {
        bail!("Invalid GitHub Enterprise hostname");
    }
    let low = s.to_ascii_lowercase();
    if low == "localhost"
        || low.ends_with(".localhost")
        || low.ends_with(".local")
        || low.ends_with(".internal")
        || low.parse::<std::net::IpAddr>().is_ok()
    {
        bail!("Refusing non-public GitHub Enterprise hostname");
    }
    let labels: Vec<&str> = low.split('.').collect();
    if labels.len() < 2
        || labels.iter().any(|lbl| {
            lbl.is_empty()
                || lbl.len() > 63
                || lbl.starts_with('-')
                || lbl.ends_with('-')
                || !lbl.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        bail!("Invalid GitHub Enterprise DNS hostname");
    }
    Ok(low)
}

/// Query GitHub Copilot user quota via `GET https://api.<host>/copilot_internal/user`.
pub(crate) fn fetch_copilot_internal_user(
    token: &str,
    enterprise_host: Option<&str>,
) -> Result<UsageSlice> {
    let api_base = match enterprise_host.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let host = sanitize_github_host(raw)?;
            let base_host = host.strip_prefix("api.").unwrap_or(&host);
            if base_host == "github.com" {
                "https://api.github.com".to_string()
            } else {
                format!("https://api.{base_host}")
            }
        }
        None => "https://api.github.com".to_string(),
    };
    let url = format!("{api_base}/copilot_internal/user");
    let mut resp = ureq::get(&url)
        .header("Accept", "application/json")
        .header("Authorization", &format!("Bearer {token}"))
        .header("User-Agent", "GitHubCopilotCLI/1.0")
        .header("Editor-Version", "vscode/1.99.0")
        .config()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .call()?;
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        bail!(AppError::unauthorized(
            "quota.copilotUnauthorized",
            "GitHub Copilot authentication expired or lacks permission; sign in again",
        ));
    }
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if !(200..300).contains(&status) {
        bail!("GitHub Copilot quota endpoint returned HTTP {status}");
    }
    let v: Value = serde_json::from_str(&body).map_err(|_| {
        AppError::i18n(
            "quota.backendInvalidQuotaData",
            "Backend did not return valid quota data",
        )
    })?;
    Ok(parse_copilot_user_response(&v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_headless_rpc_free_limited_payload() {
        // Real response captured from GitHub Copilot CLI 1.0.128 `account.getQuota`.
        let quota_snaps = json!({
            "chat": {
                "isUnlimitedEntitlement": false,
                "entitlementRequests": 200,
                "usedRequests": 0,
                "remainingPercentage": 100,
                "resetDate": "2027-01-01T00:00:00.000Z",
                "hasQuota": true,
                "tokenBasedBilling": true
            },
            "completions": {
                "isUnlimitedEntitlement": false,
                "entitlementRequests": 2000,
                "usedRequests": 500,
                "remainingPercentage": 75,
                "resetDate": "2027-01-01T00:00:00.000Z",
                "hasQuota": true,
                "tokenBasedBilling": true
            },
            "premium_interactions": {
                "isUnlimitedEntitlement": false,
                "entitlementRequests": 0,
                "usedRequests": 0,
                "remainingPercentage": 0,
                "hasQuota": false,
                "tokenBasedBilling": true
            }
        });
        let slice = parse_copilot_quota_snapshots(
            &quota_snaps,
            Some("individual"),
            Some("free_limited_copilot"),
            Some("octocat"),
            None,
        );
        assert_eq!(slice.plan.as_deref(), Some("Copilot Free"));
        assert_eq!(slice.identity.as_deref(), Some("octocat"));
        // Inactive premium_interactions (hasQuota=false, entitlement=0) must be filtered out.
        assert_eq!(slice.windows.len(), 2);
        assert_eq!(slice.windows[0].label, "Chat");
        assert_eq!(slice.windows[0].used_percent, json!(0.0));
        assert_eq!(slice.windows[0].detail.as_deref(), Some("0 / 200"));
        assert_eq!(slice.windows[1].label, "Completions");
        assert_eq!(slice.windows[1].used_percent, json!(25.0));
        assert_eq!(slice.windows[1].detail.as_deref(), Some("500 / 2000"));
    }

    #[test]
    fn parses_pro_plan_premium_and_filters_unlimited_chat() {
        let v = json!({
            "login": "dev",
            "copilot_plan": "business",
            "quota_reset_date": "2027-01-01",
            "quota_snapshots": {
                "premium_interactions": {
                    "entitlement": 300,
                    "remaining": 255,
                    "percent_remaining": 85.0,
                    "unlimited": false
                },
                "chat": { "unlimited": true },
                "completions": { "unlimited": true }
            }
        });
        let slice = parse_copilot_user_response(&v);
        assert_eq!(slice.plan.as_deref(), Some("Copilot Business"));
        assert_eq!(slice.windows.len(), 1);
        assert_eq!(slice.windows[0].label, "Premium Requests");
        assert_eq!(slice.windows[0].used_percent, json!(15.0));
        assert_eq!(slice.windows[0].detail.as_deref(), Some("45 / 300"));
        assert!(slice.windows[0].resets_at.as_i64().is_some());
    }
}
