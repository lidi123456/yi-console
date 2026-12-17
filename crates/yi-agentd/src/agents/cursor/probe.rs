//! Cursor Agent ACP model, dynamic model config, DashboardService quota, and API-key verification probes.

use crate::adapters;
use crate::adapters::acp::AcpDialect;
use crate::hub::Hub;
use crate::probe::{
    converse_in_env, enrich_quota, err_detail, run_acp_probe, store_quota_cache,
    tool_not_found_err, Probe, ProbeEnv, QuotaInfo, QuotaWindow, Step,
    MODELS_TIMEOUT, TIMEOUT,
};
use crate::util::now_ms;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use yi_proto::*;

struct CursorAcpProbe;

impl crate::probe::AcpProbeDialect for CursorAcpProbe {
    fn classify_skill_command(&self, raw_desc: &str) -> Option<&'static str> {
        crate::agents::cursor::cursor_skill_scope(raw_desc)
    }
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::cursor::ID, crate::agents::cursor::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::cursor::ID))?;
    run_acp_probe(
        crate::agents::cursor::ID,
        &program,
        crate::adapters::acp::CursorDialect::new().acp_arg(),
        crate::adapters::acp::CursorDialect::new().client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        CursorAcpProbe,
    )
    .await
}

/// Cursor lists a model's parameters only after a session switches to it. Switch an empty session to `model`,
/// read them, and switch back, since Cursor remembers the last model for its next session. `cwd` is the
/// session's directory: Cursor refuses to set up a session in some directories ("Failed to initialize session services").
pub(crate) async fn cursor_model_config(
    hub: &Arc<Hub>,
    settings: &DaemonSettings,
    model: &str,
    cwd: &Path,
    account_id: Option<&str>,
) -> Result<Vec<ModelConfigOption>> {
    let cursor_id = AgentId::builtin(crate::agents::cursor::ID);
    let resolved = hub.accounts.resolve(&cursor_id, account_id);
    if let Some(res) = &resolved {
        if res.auth_kind == AccountAuthKind::Oauth {
            super::accounts::ensure_cursor_oauth_host_clean(&hub.accounts, &res.id)?;
        }
    }
    let program = crate::tools::resolve_agent_binary(crate::agents::cursor::ID, crate::agents::cursor::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::cursor::ID))?;
    let penv = resolved.as_ref().map(ProbeEnv::from_resolved).unwrap_or_default();
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
        "clientCapabilities":crate::adapters::acp::CursorDialect::new().client_capabilities(),
        "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}});
    let set = |id: u64, sid: &str, value: &str| {
        json!({"jsonrpc":"2.0","id":id,"method":"session/set_config_option",
        "params":{"sessionId":sid,"configId":"model","value":value}})
    };
    let (mut sid, mut original) = (String::new(), None::<String>);
    let mut found: Result<Vec<ModelConfigOption>> = Err(AppError::i18n(
        "quota.cursorNoModelConfig",
        "Cursor did not return model parameters",
    )
    .into());
    let cwd_s = cwd.display().to_string();
    converse_in_env(
        crate::agents::cursor::ID,
        &program,
        &penv,
        &["acp"],
        cwd,
        Duration::from_secs(90),
        vec![init],
        |v| {
            let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                return Step::Wait;
            };
            let r = &v["result"];
            let error = v["error"]["data"]["message"]
                .as_str()
                .or(v["error"]["message"].as_str())
                .map(str::to_string);
            match id {
                1 => Step::Send(vec![json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd_s,"mcpServers":[]}})]),
                2 => {
                    if let Some(e) = error {
                        found = Err(anyhow!("{e}"));
                        return Step::Done;
                    }
                    sid = r["sessionId"].as_str().unwrap_or("").to_string();
                    original = adapters::acp::config_params(r).and_then(|(m, _)| m);
                    Step::Send(vec![set(3, &sid, model)])
                }
                // A failed switch is often Cursor's own model list request failing; try once more
                3 if error.is_some() => Step::Send(vec![set(4, &sid, model)]),
                3 | 4 => {
                    if let Some(e) = error {
                        found = Err(anyhow!("{e}"));
                        return Step::Done;
                    }
                    found = adapters::acp::config_params(r)
                        .map(|(_, p)| p)
                        .ok_or_else(|| {
                            AppError::i18n(
                                "quota.cursorNoModelConfig",
                                "Cursor did not return model parameters",
                            )
                            .into()
                        });
                    match original.as_deref().filter(|o| *o != model) {
                        Some(o) => Step::Send(vec![set(5, &sid, o)]),
                        None => Step::Done,
                    }
                }
                5 => Step::Done,
                _ => Step::Wait,
            }
        },
    )
    .await?;
    found
}

pub(crate) fn cursor_api_endpoint(penv: &ProbeEnv) -> String {
    penv.env
        .get("CURSOR_API_ENDPOINT")
        .or_else(|| penv.env.get("CURSOR_API_BASE_URL"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| crate::tools::host_env_var("CURSOR_API_ENDPOINT"))
        .or_else(|| crate::tools::host_env_var("CURSOR_API_BASE_URL"))
        .unwrap_or_else(|| "https://api2.cursor.sh".to_string())
        .trim_end_matches('/')
        .to_string()
}

fn cursor_auth_api_key(bytes: &[u8]) -> Option<String> {
    super::accounts::cursor_auth_api_key(bytes)
}

/// Validate a `CURSOR_API_KEY` on save/capture:
/// - Rejects HTTP 401/403 immediately with a clear invalid-key error.
/// - Returns `Ok(Some((identity, raw_quota)))` when the Cursor API responds.
/// - Returns `Ok(None)` on offline / transport errors so offline setup still works.
pub(crate) fn verify_cursor_api_key(
    api_key: &str,
    base_url: Option<&str>,
) -> Result<Option<(AccountIdentity, Value)>> {
    let key = api_key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    let endpoint = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| crate::tools::host_env_var("CURSOR_API_ENDPOINT"))
        .or_else(|| crate::tools::host_env_var("CURSOR_API_BASE_URL"))
        .unwrap_or_else(|| "https://api2.cursor.sh".to_string())
        .trim_end_matches('/')
        .to_string();
    let url = format!("{endpoint}/auth/exchange_user_api_key");
    let resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {key}"))
        .config()
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .send(&b"{}"[..]);
    let mut resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(401 | 403)) => bail!(AppError::unauthorized(
            "account.cursorApiKeyInvalid",
            "CURSOR_API_KEY is invalid or lacks permission",
        )),
        Err(ureq::Error::StatusCode(code)) => bail!(AppError::i18n(
            "account.cursorApiKeyVerifyHttp",
            format!("CURSOR_API_KEY verification failed (HTTP {code})"),
        )
        .param("status", code)),
        Err(_) => return Ok(None),
    };
    let Ok(body) = resp.body_mut().read_to_string() else {
        return Ok(None);
    };
    let Ok(v) = serde_json::from_str::<Value>(&body) else {
        return Ok(None);
    };
    let Some(token) = v["accessToken"].as_str().filter(|t| !t.is_empty()) else {
        bail!(AppError::unauthorized(
            "account.cursorApiKeyExchangeFailed",
            "Failed to exchange CURSOR_API_KEY for an access token",
        ));
    };
    let Ok(q) = cursor_usage_with_token(&endpoint, token) else {
        return Ok(None);
    };
    let email = q["account"]["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let plan = q["account"]["plan"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let ident = AccountIdentity {
        account_key: email.clone(),
        email,
        plan,
        workspace: base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
    };
    Ok(Some((ident, q)))
}

pub(crate) fn cache_verified_cursor_quota(
    base_dir: &Path,
    acc: &AccountProfileView,
    raw_quota: Value,
) {
    let now = now_ms();
    let penv = ProbeEnv {
        auth_kind: Some(acc.auth_kind),
        identity: acc.identity.clone(),
        account_id: Some(acc.id.clone()),
        account_label: Some(acc.label.clone()),
        ..Default::default()
    };
    let cursor_id = AgentId::builtin(crate::agents::cursor::ID);
    let enriched = enrich_quota(raw_quota, &cursor_id, &penv, now);
    store_quota_cache(base_dir, &cursor_id, Some(&acc.id), &enriched, now);
}

fn cursor_token_from_bytes(bytes: &[u8]) -> Result<String> {
    let auth: Value = serde_json::from_slice(bytes)?;
    auth["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(String::from)
        .ok_or_else(|| {
            AppError::unauthorized("account.cursorNotLoggedIn", "cursor-agent is not signed in")
                .into()
        })
}

fn cursor_exchange_api_key(endpoint: &str, api_key: &str) -> Result<String> {
    let url = format!("{endpoint}/auth/exchange_user_api_key");
    let mut resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", &format!("Bearer {api_key}"))
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .send(&b"{}"[..])
        .map_err(|e| match e {
            ureq::Error::StatusCode(401 | 403) => AppError::unauthorized(
                "account.cursorApiKeyInvalid",
                "CURSOR_API_KEY is invalid or lacks permission",
            )
            .into(),
            e => anyhow!("{e}"),
        })?;
    let v: Value = serde_json::from_str(&resp.body_mut().read_to_string()?)?;
    v["accessToken"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(String::from)
        .ok_or_else(|| {
            AppError::unauthorized(
                "account.cursorApiKeyExchangeFailed",
                "Failed to exchange CURSOR_API_KEY for an access token",
            )
            .into()
        })
}

fn cursor_call_at(endpoint: &str, token: &str, method: &str) -> Result<Value> {
    let url = format!("{endpoint}/aiserver.v1.DashboardService/{method}");
    let mut resp = ureq::post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("Authorization", &format!("Bearer {token}"))
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .send(&b"{}"[..])
        .map_err(|e| match e {
            ureq::Error::StatusCode(401 | 403) => AppError::unauthorized(
                "account.cursorLoginExpired",
                "Login expired; run cursor-agent once to refresh authentication",
            )
            .into(),
            e => anyhow!("{e}"),
        })?;
    Ok(serde_json::from_str(&resp.body_mut().read_to_string()?)?)
}

fn cursor_usage_with_token(endpoint: &str, token: &str) -> Result<Value> {
    let usage = cursor_call_at(endpoint, token, "GetCurrentPeriodUsage")?;
    let plan = cursor_call_at(endpoint, token, "GetPlanInfo").unwrap_or(Value::Null);
    let hard = cursor_call_at(endpoint, token, "GetHardLimit").unwrap_or(Value::Null);
    let me = cursor_call_at(endpoint, token, "GetMe").unwrap_or(Value::Null);
    let mut q = cursor_quota(&usage, &plan, &hard);
    if let Some(email) = me["email"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        q["account"]["email"] = json!(email);
    }
    Ok(q)
}

pub(crate) async fn cursor_api_key_account(
    api_key: &str,
    endpoint: &str,
    identity: &AccountIdentity,
) -> Result<Value> {
    let key = api_key.to_string();
    let ep = endpoint.to_string();
    let mut q = tokio::task::spawn_blocking(move || {
        let token = cursor_exchange_api_key(&ep, &key)?;
        cursor_usage_with_token(&ep, &token)
    })
    .await??;
    if q["account"]["email"].is_null() {
        if let Some(email) = &identity.email {
            q["account"]["email"] = json!(email);
        }
    }
    if q["account"]["plan"].is_null() {
        if let Some(plan) = &identity.plan {
            q["account"]["plan"] = json!(plan);
        }
    }
    Ok(q)
}

/// Cursor: resolve host `CURSOR_API_KEY` precedence, or isolated OAuth account from `cursor-agent about` + DashboardService.
pub(crate) async fn cursor_account(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let endpoint = cursor_api_endpoint(penv);
    if penv.auth_kind.is_none() {
        if let Some(env_key) = crate::tools::host_env_var("CURSOR_API_KEY") {
            return cursor_api_key_account(&env_key, &endpoint, &penv.identity).await;
        }
        if let Ok(bytes) = std::fs::read(cursor_auth_file()) {
            if let Some(file_key) = cursor_auth_api_key(&bytes) {
                return cursor_api_key_account(&file_key, &endpoint, &penv.identity).await;
            }
        }
    }

    // If host auth.json was overwritten by a CURSOR_API_KEY run, probe the OAuth snapshot directly instead of touching disk.
    if penv.auth_kind == Some(AccountAuthKind::Oauth) {
        if let Ok(bytes) = std::fs::read(cursor_auth_file()) {
            if super::accounts::cursor_bytes_are_api_key(&bytes) {
                if let Some(clean_bytes) = &penv.fallback_auth_bytes {
                    let token = cursor_token_from_bytes(clean_bytes)?;
                    let ep = endpoint.clone();
                    let mut q = tokio::task::spawn_blocking(move || cursor_usage_with_token(&ep, &token))
                        .await??;
                    if q["account"]["email"].is_null() {
                        if let Some(email) = &penv.identity.email {
                            q["account"]["email"] = json!(email);
                        }
                    }
                    return Ok(q);
                }
                bail!(AppError::unauthorized(
                    "account.cursorCredentialsAreApiKey",
                    "Saved credentials for this Cursor OAuth account are an API key instead of a web OAuth login; click Re-login in Account Manager to authorize",
                ));
            }
        }
    }

    let program = crate::tools::resolve_agent_binary(crate::agents::cursor::ID, crate::agents::cursor::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::cursor::ID))?;
    let mut cmd: tokio::process::Command =
        adapters::std_command(&program, &["about".to_string()]).into();
    for k in &penv.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &penv.env {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = tokio::time::timeout(TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            AppError::timeout("quota.probeTimeout", "Timed out querying cursor")
                .param("tool", crate::agents::cursor::ID)
        })??;
    let text = String::from_utf8_lossy(&out.stdout);
    let field = |name: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(name).map(|v| v.trim().to_string()))
            .filter(|v| !v.is_empty())
    };
    let email = field("User Email");
    let tier = field("Subscription Tier");
    // Same as /usage in cursor-agent: query the backend with the token it saved at login
    let ep = endpoint.clone();
    match tokio::task::spawn_blocking(move || cursor_usage(&ep)).await? {
        Ok(mut q) => {
            if q["account"]["plan"].is_null() {
                q["account"]["plan"] = json!(tier);
            }
            if q["account"]["email"].is_null() || email.is_some() {
                if let Some(e) = email {
                    q["account"]["email"] = json!(e);
                }
            }
            Ok(q)
        }
        Err(e) => Ok(QuotaInfo {
            account: json!({"email": email, "plan": tier}),
            windows: vec![],
            note: Some(format!(
                "Failed to read usage: {e}. You can also run /usage in cursor-agent or check cursor.com/dashboard"
            )),
            note_detail: Some(
                ErrorDetail::new("quota.cursorUsageReadFailed")
                    .param_cause("cause", err_detail(&e), e.to_string()),
            ),
        }
        .to_value()),
    }
}

/// Where cursor-agent keeps its login info (matching its own implementation).
fn cursor_auth_file() -> PathBuf {
    let home = crate::paths::home();
    if cfg!(windows) {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Roaming"))
            .join("Cursor")
            .join("auth.json")
    } else if cfg!(target_os = "macos") {
        home.join(".cursor").join("auth.json")
    } else {
        std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join(".config"))
            .join("cursor")
            .join("auth.json")
    }
}

fn cursor_usage(endpoint: &str) -> Result<Value> {
    let path = cursor_auth_file();
    let token = match std::fs::read(&path) {
        Ok(bytes) => cursor_token_from_bytes(&bytes)?,
        Err(_) => {
            #[cfg(target_os = "macos")]
            {
                let kr = crate::keyring::snapshot(&super::KEYRING_SPEC).unwrap_or_default();
                let from_kr = kr
                    .into_iter()
                    .find(|e| {
                        !e.secret.trim().is_empty()
                            && (e.service.contains("cursor-access-token")
                                || e.service.eq_ignore_ascii_case("cursor"))
                    })
                    .map(|e| e.secret.trim().to_string());
                if let Some(tok) = from_kr {
                    tok
                } else {
                    return Err(AppError::unauthorized(
                        "account.cursorAuthFileNotFound",
                        "cursor-agent login credentials not found",
                    )
                    .into());
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(AppError::unauthorized(
                    "account.cursorAuthFileNotFound",
                    "cursor-agent login credentials not found",
                )
                .into());
            }
        }
    };
    cursor_usage_with_token(endpoint, &token)
}

/// Amounts are in cents, times are millisecond strings.
pub(crate) fn cursor_quota(usage: &Value, plan: &Value, hard: &Value) -> Value {
    let num = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()));
    let reset = num(&usage["billingCycleEnd"])
        .filter(|v| *v > 0.0)
        .or_else(|| num(&plan["planInfo"]["billingCycleEnd"]))
        .map(|v| json!(v as i64))
        .unwrap_or(Value::Null);
    let pu = &usage["planUsage"];
    let mut windows: Vec<QuotaWindow> = vec![];
    // Same as cursor-agent's /usage: three percentages for total plan usage, Auto, and named models (API)
    if pu.is_object() {
        let used = num(&pu["includedSpend"]).unwrap_or(0.0);
        let limit = num(&pu["limit"]).unwrap_or(0.0);
        let pct = num(&pu["totalPercentUsed"]).or((limit > 0.0).then(|| used / limit * 100.0));
        windows.push(QuotaWindow {
            label: "Plan Usage".to_string(),
            label_key: Some("quota.planUsage".to_string()),
            label_params: None,
            used_percent: json!(pct),
            resets_at: reset.clone(),
            detail: None,
            detail_i18n: None,
        });
        for (k, label, label_key) in [
            ("autoPercentUsed", "Auto Models", "quota.autoModels"),
            ("apiPercentUsed", "Named Models (API)", "quota.namedModelsApi"),
        ] {
            windows.push(QuotaWindow {
                label: label.to_string(),
                label_key: Some(label_key.to_string()),
                label_params: None,
                used_percent: json!(num(&pu[k]).unwrap_or(0.0)),
                resets_at: reset.clone(),
                detail: None,
                detail_i18n: None,
            });
        }
    }
    // Pay-as-you-go, using cursor-agent's rules (fields with 0 values may be omitted in proto3 JSON)
    let sl = &usage["spendLimitUsage"];
    let used = num(&sl["individualUsed"]).unwrap_or(0.0) / 100.0;
    let own = num(&sl["individualLimit"]).map(|c| if c > 0.0 { Some(c / 100.0) } else { None });
    let hard_obj = hard.is_object() && !hard.as_object().unwrap().is_empty();
    let no_ubp = hard["noUsageBasedAllowed"].as_bool() == Some(true);
    let hard_limit = num(&hard["hardLimit"]).unwrap_or(0.0);
    enum Od {
        Fixed(f64),
        Unlimited,
        Disabled,
        Unknown,
    }
    let od = if sl["limitType"] == "team" {
        match own {
            Some(Some(l)) => Od::Fixed(l),
            Some(None) => Od::Disabled,
            None if hard_obj => {
                if no_ubp || hard_limit <= 0.0 {
                    Od::Disabled
                } else {
                    Od::Unlimited
                }
            }
            None if num(&sl["pooledLimit"]).unwrap_or(0.0) > 0.0 => Od::Unlimited,
            None => Od::Unknown,
        }
    } else if !hard_obj {
        match own {
            Some(Some(l)) => Od::Fixed(l),
            Some(None) => Od::Disabled,
            None => Od::Unknown,
        }
    } else if no_ubp {
        Od::Disabled
    } else if hard_limit >= 2147483647.0 {
        Od::Unlimited
    } else if hard_limit > 0.0 {
        Od::Fixed(hard_limit)
    } else {
        Od::Disabled
    };
    let money = |d: f64| format!("${d:.2}");
    let (pct, detail, detail_i18n) = match od {
        Od::Fixed(l) => (
            Some(used / l * 100.0),
            format!("{} / {}", money(used), money(l)),
            None,
        ),
        Od::Unlimited => {
            let amt = money(used);
            (
                None,
                format!("Used {amt}, unlimited"),
                Some(ErrorDetail::new("quota.usedUnlimited").param("used", amt)),
            )
        }
        Od::Disabled if used > 0.0 => {
            let amt = money(used);
            (
                None,
                format!("Used {amt}, disabled"),
                Some(ErrorDetail::new("quota.usedDisabled").param("used", amt)),
            )
        }
        Od::Disabled => (
            None,
            "Disabled".to_string(),
            Some(ErrorDetail::new("quota.disabled")),
        ),
        Od::Unknown => {
            if used > 0.0 {
                let amt = money(used);
                (
                    None,
                    format!("Used {amt}"),
                    Some(ErrorDetail::new("quota.usedAmount").param("used", amt)),
                )
            } else {
                (
                    None,
                    "Unavailable".to_string(),
                    Some(ErrorDetail::new("quota.unavailable")),
                )
            }
        }
    };
    if sl.is_object() || hard_obj {
        windows.push(QuotaWindow {
            label: "Pay-as-you-go".to_string(),
            label_key: Some("quota.payAsYouGo".to_string()),
            label_params: None,
            used_percent: json!(pct),
            resets_at: reset,
            detail: Some(detail),
            detail_i18n,
        });
    }
    let (note, note_detail) = if pu.is_object() {
        (None, None)
    } else {
        (
            Some(
                "Usage breakdown is unavailable via CLI for this plan; check cursor.com/dashboard"
                    .to_string(),
            ),
            Some(ErrorDetail::new("quota.cursorPlanCliUnavailable")),
        )
    };
    QuotaInfo {
        account: json!({"plan": plan["planInfo"]["planName"]}),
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
    fn cursor_quota_shape() {
        let usage = json!({"billingCycleEnd":"1794881855000","planUsage":{"includedSpend":807,"limit":2000,
            "autoPercentUsed":0,"apiPercentUsed":20.175,"totalPercentUsed":3.228},
            "spendLimitUsage":{"individualLimit":0,"limitType":"team"}});
        let plan = json!({"planInfo":{"planName":"Team"}});
        let q = cursor_quota(&usage, &plan, &json!({"hardLimit":5000}));
        assert_eq!(q["account"]["plan"], "Team");
        assert_eq!(q["windows"][0]["usedPercent"], 3.228);
        assert_eq!(q["windows"][0]["resetsAt"], 1794881855000i64);
        assert_eq!(q["windows"][3]["detail"], "Disabled");
        assert_eq!(q["windows"][3]["detailI18n"]["key"], "quota.disabled");
        let q = cursor_quota(
            &json!({"spendLimitUsage":{"individualUsed":1234}}),
            &plan,
            &json!({"hardLimit":50}),
        );
        assert_eq!(q["windows"][0]["detail"], "$12.34 / $50.00");
    }

    #[test]
    fn cursor_auth_helpers_detect_api_key_and_endpoint() {
        assert_eq!(
            cursor_auth_api_key(br#"{"accessToken":"t","apiKey":"key_abc"}"#).as_deref(),
            Some("key_abc")
        );
        assert_eq!(cursor_auth_api_key(br#"{"accessToken":"t"}"#), None);
        assert_eq!(
            cursor_token_from_bytes(br#"{"accessToken":"tok_1"}"#).unwrap(),
            "tok_1"
        );
        let mut penv = ProbeEnv::default();
        penv.env.insert(
            "CURSOR_API_ENDPOINT".into(),
            "https://custom.cursor.example/".into(),
        );
        assert_eq!(cursor_api_endpoint(&penv), "https://custom.cursor.example");
    }
}
