//! Goose ACP model probe and multi-provider subscription / credit quota probe
//! (ChatGPT OAuth Wham, GitHub Copilot internal API, OpenRouter `/api/v1/key`).

use crate::agents::common::chatgpt_wham::{fetch_chatgpt_wham_usage, UsageSlice};
use crate::agents::common::github_copilot_quota::fetch_copilot_internal_user;
use crate::probe::{
    run_acp_probe, tool_not_found_err, AcpProbeDialect, Probe, ProbeEnv, QuotaInfo, QuotaWindow,
    MODELS_TIMEOUT,
};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::time::Duration;
use yi_proto::*;

struct GooseAcpProbe;

impl AcpProbeDialect for GooseAcpProbe {
    fn delete_session_method(&self) -> Option<&'static str> {
        Some("session/delete")
    }

    fn record_session_new_error(&self) -> bool {
        true
    }
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;

    let mut env_copy = penv.clone();
    if super::provider_auth::should_disable_keyring(&env_copy.env) {
        env_copy
            .env
            .insert("GOOSE_DISABLE_KEYRING".into(), "true".into());
    }

    let caps = json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false});
    let acp = run_acp_probe(
        super::ID,
        &program,
        "acp",
        caps,
        &env_copy,
        MODELS_TIMEOUT,
        GooseAcpProbe,
    )
    .await;

    match acp {
        Ok(mut out) => {
            if out.models.is_empty() {
                let db = super::history::goose_db_path();
                out.models =
                    tokio::task::spawn_blocking(move || super::history::read_inventory_models(&db))
                        .await
                        .unwrap_or_default();
            }
            Ok(out)
        }
        Err(err) => {
            let db = super::history::goose_db_path();
            let fallback =
                tokio::task::spawn_blocking(move || super::history::read_inventory_models(&db))
                    .await
                    .unwrap_or_default();
            if !fallback.is_empty() {
                return Ok(Probe {
                    models: fallback,
                    ..Default::default()
                });
            }
            Err(err)
        }
    }
}

pub(crate) fn parse_openrouter_key_response(v: &Value) -> Option<QuotaWindow> {
    let data = v.get("data").filter(|d| d.is_object())?;
    let usage = data["usage"].as_f64().unwrap_or(0.0);
    let limit = data["limit"].as_f64();
    let remaining = data["limit_remaining"].as_f64();
    let is_free = data["is_free_tier"].as_bool().unwrap_or(false);

    let (used_percent, detail) = match limit.filter(|l| *l > 0.0) {
        Some(lim) => {
            let pct = ((usage / lim) * 100.0).clamp(0.0, 100.0).round() as u64;
            let rem = remaining.unwrap_or((lim - usage).max(0.0));
            (json!(pct), Some(format!("${usage:.2} / ${lim:.2} (${rem:.2} left)")))
        }
        None => (
            Value::Null,
            Some(if is_free {
                format!("${usage:.2} used (Free tier)")
            } else {
                format!("${usage:.2} used")
            }),
        ),
    };
    Some(QuotaWindow {
        label: "OpenRouter".into(),
        label_key: Some("quota.openrouter".into()),
        label_params: None,
        used_percent,
        resets_at: Value::Null,
        detail,
        detail_i18n: None,
    })
}

fn fetch_openrouter_quota(api_key: &str) -> Result<Option<QuotaWindow>> {
    let resp = ureq::get("https://openrouter.ai/api/v1/key")
        .header("Authorization", &format!("Bearer {}", api_key.trim()))
        .config()
        .timeout_global(Some(Duration::from_secs(12)))
        .max_redirects(0)
        .build()
        .call();
    let mut r = match resp {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(code @ (401 | 403))) => {
            return Err(AppError::unauthorized(
                "quota.openrouterUnauthorized",
                format!("OpenRouter rejected the API key (HTTP {code})"),
            )
            .into());
        }
        Err(ureq::Error::StatusCode(code)) => {
            return Err(AppError::i18n(
                "quota.usageReadFailed",
                format!("OpenRouter returned HTTP {code}"),
            )
            .param("cause", format!("OpenRouter HTTP {code}"))
            .into());
        }
        Err(e) => {
            return Err(AppError::i18n(
                "quota.usageReadFailed",
                format!("OpenRouter request failed: {e}"),
            )
            .param("cause", e.to_string())
            .into());
        }
    };
    let text = r.body_mut().read_to_string()?;
    let val: Value = serde_json::from_str(&text)?;
    Ok(parse_openrouter_key_response(&val))
}

pub(crate) fn build_goose_quota(
    chatgpt: Option<Result<UsageSlice>>,
    copilot: Option<Result<UsageSlice>>,
    openrouter: Option<Result<Option<QuotaWindow>>>,
    providers_label: Option<String>,
    has_any_auth: bool,
) -> Result<Value> {
    let mut windows = Vec::new();
    let mut plan: Option<String> = None;
    let mut email: Option<String> = None;
    let mut attempted = 0usize;
    let mut first_err: Option<anyhow::Error> = None;

    if let Some(res) = chatgpt {
        attempted += 1;
        match res {
            Ok(slice) => {
                if plan.is_none() {
                    plan = slice.plan;
                }
                if email.is_none() {
                    email = slice.identity;
                }
                windows.extend(slice.windows);
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    if let Some(res) = copilot {
        attempted += 1;
        match res {
            Ok(slice) => {
                if plan.is_none() {
                    plan = slice.plan;
                }
                if email.is_none() {
                    email = slice.identity;
                }
                windows.extend(slice.windows);
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    if let Some(res) = openrouter {
        attempted += 1;
        match res {
            Ok(Some(or_win)) => windows.push(or_win),
            Ok(None) => {}
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }

    if !windows.is_empty() {
        let (note, note_detail) = match first_err {
            Some(err) => {
                let cause = err.to_string();
                (
                    Some(format!("Some provider quota checks failed: {cause}")),
                    Some(ErrorDetail::new("quota.usageReadFailed").param("cause", cause)),
                )
            }
            None => (None, None),
        };
        return Ok(QuotaInfo {
            account: json!({
                "plan": plan.or(providers_label),
                "email": email,
            }),
            windows,
            note,
            note_detail,
        }
        .to_value());
    }

    // Never silently swallow provider failures into a cached OK fallback when all attempted probes failed.
    if attempted > 0 {
        if let Some(err) = first_err {
            return Err(err);
        }
    }

    let (note, note_detail) = if has_any_auth {
        (
            Some(
                "Connected via API key providers (no subscription quota endpoint available)"
                    .to_string(),
            ),
            Some(ErrorDetail::new("quota.gooseApiKeyOnlyNote")),
        )
    } else {
        (
            Some(
                "No Goose providers configured yet; open Account Manager or run `goose configure`"
                    .to_string(),
            ),
            Some(ErrorDetail::new("quota.gooseNotConnected")),
        )
    };
    Ok(QuotaInfo {
        account: json!({
            "plan": providers_label,
            "email": Value::Null,
        }),
        windows: vec![],
        note,
        note_detail,
    }
    .to_value())
}

pub(crate) async fn probe_quota() -> Result<Value> {
    let (providers_label, has_any_auth, chatgpt_oauth, copilot_tok, openrouter_key) =
        tokio::task::spawn_blocking(|| {
            let (cnt, label) = super::provider_auth::summary_counts();
            let env_vars = super::provider_auth::goose_detected_env_vars();
            let active_prov = super::provider_auth::active_provider_name();
            let has_any = cnt > 0 || !env_vars.is_empty() || active_prov.is_some();
            let display_label = label.or(active_prov);
            (
                display_label,
                has_any,
                super::provider_auth::read_chatgpt_oauth(),
                super::provider_auth::read_copilot_token(),
                super::provider_auth::read_openrouter_key(),
            )
        })
        .await?;

    let chatgpt_fut = async {
        match chatgpt_oauth {
            Some(oauth) => Some(
                tokio::task::spawn_blocking(move || fetch_chatgpt_wham_usage(&oauth))
                    .await
                    .unwrap_or_else(|e| Err(anyhow!("ChatGPT quota task failed: {e}"))),
            ),
            None => None,
        }
    };

    let copilot_fut = async {
        match copilot_tok {
            Some(tok) => Some(
                tokio::task::spawn_blocking(move || fetch_copilot_internal_user(&tok, None))
                    .await
                    .unwrap_or_else(|e| Err(anyhow!("Copilot quota task failed: {e}"))),
            ),
            None => None,
        }
    };

    let openrouter_fut = async {
        match openrouter_key {
            Some(key) => Some(
                tokio::task::spawn_blocking(move || fetch_openrouter_quota(&key))
                    .await
                    .unwrap_or_else(|e| Err(anyhow!("OpenRouter quota task failed: {e}"))),
            ),
            None => None,
        }
    };

    let (chatgpt_res, copilot_res, openrouter_res) =
        tokio::join!(chatgpt_fut, copilot_fut, openrouter_fut);

    build_goose_quota(
        chatgpt_res,
        copilot_res,
        openrouter_res,
        providers_label,
        has_any_auth,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openrouter_key_limits_and_fallbacks() {
        let resp = json!({
            "data": {
                "usage": 4.25,
                "limit": 10.0,
                "limit_remaining": 5.75,
                "is_free_tier": false
            }
        });
        let w = parse_openrouter_key_response(&resp).unwrap();
        assert_eq!(w.used_percent, json!(43));
        assert!(w.detail.as_ref().unwrap().contains("$4.25 / $10.00"));

        let q = build_goose_quota(None, None, Some(Ok(Some(w.clone()))), Some("OpenRouter".into()), true)
            .unwrap();
        assert_eq!(q["windows"].as_array().unwrap().len(), 1);
        assert!(q["note"].is_null());

        let api_only = build_goose_quota(None, None, None, Some("Anthropic".into()), true).unwrap();
        assert_eq!(api_only["noteDetail"]["key"], json!("quota.gooseApiKeyOnlyNote"));

        let empty = build_goose_quota(None, None, None, None, false).unwrap();
        assert_eq!(empty["noteDetail"]["key"], json!("quota.gooseNotConnected"));

        // When all attempted providers error, build_goose_quota must propagate Err instead of caching Ok.
        let err = build_goose_quota(
            None,
            None,
            Some(Err(anyhow!("OpenRouter 401"))),
            Some("OpenRouter".into()),
            true,
        );
        assert!(err.is_err());

        // Partial failure alongside valid windows surfaces warning note_detail.
        let partial = build_goose_quota(
            Some(Err(anyhow!("ChatGPT expired"))),
            None,
            Some(Ok(Some(w))),
            Some("OpenRouter".into()),
            true,
        )
        .unwrap();
        assert_eq!(partial["windows"].as_array().unwrap().len(), 1);
        assert_eq!(partial["noteDetail"]["key"], json!("quota.usageReadFailed"));
    }
}
