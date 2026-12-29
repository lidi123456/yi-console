//! Codex CLI model, quota, cold skills, and API-key endpoint probes.

use crate::adapters;
use crate::agents::common::chatgpt_wham::{CHATGPT_LOGIN_EXPIRED, CHATGPT_LOGIN_EXPIRED_KEY};
use crate::hub::Hub;
use crate::probe::{
    converse_in_env, fetch_models_count, probe_dir, tool_not_found_err, window_label, Probe,
    ProbeEnv, QuotaInfo, QuotaWindow, Step, MODELS_TIMEOUT, TIMEOUT,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
use yi_proto::*;

pub(crate) const CODEX_LOGIN_EXPIRED: &str = CHATGPT_LOGIN_EXPIRED;
pub(crate) const CODEX_LOGIN_EXPIRED_KEY: &str = CHATGPT_LOGIN_EXPIRED_KEY;

pub(crate) async fn probe(
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    want_quota: bool,
) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::codex::ID, crate::agents::codex::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::codex::ID))?;
    let mut out = Probe::default();
    let (mut account, mut limits) = (Value::Null, Value::Null);
    let mut requires_auth = false;
    let mut models_error = None;
    let mut waiting = 0;
    let init = json!({"id":1,"method":"initialize",
        "params":{"clientInfo":{"name":adapters::codex::CLIENT_NAME,"title":"Yi Console","version":DAEMON_VERSION}}});
    let timeout = if want_quota { TIMEOUT } else { MODELS_TIMEOUT };
    converse_in_env(
        crate::agents::codex::ID,
        &program,
        penv,
        &["app-server"],
        &probe_dir(),
        timeout,
        vec![init],
        |v| {
            let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                return Step::Wait;
            };
            let r = &v["result"];
            match id {
                1 => {
                    let mut m = vec![
                        json!({"method":"initialized"}),
                        json!({"id":4,"method":"model/list","params":{}}),
                    ];
                    waiting = 1;
                    if want_quota {
                        m.push(json!({"id":2,"method":"account/read","params":{}}));
                        m.push(json!({"id":3,"method":"account/rateLimits/read"}));
                        waiting = 3;
                    }
                    return Step::Send(m);
                }
                2 => {
                    account = r["account"].clone();
                    requires_auth = r["requiresOpenaiAuth"].as_bool().unwrap_or(false);
                }
                3 => limits = r["rateLimits"].clone(),
                4 => match v.get("error") {
                    Some(e) => {
                        models_error = Some(
                            e["message"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| e.to_string()),
                        )
                    }
                    None => out.models = adapters::codex::parse_models(r),
                },
                _ => return Step::Wait,
            }
            waiting -= 1;
            if waiting == 0 {
                Step::Done
            } else {
                Step::Wait
            }
        },
    )
    .await?;
    // Codex reports a ChatGPT login whose tokens can't be refreshed as "no account" (and rate limits fail with 401).
    // Say so instead of "no quota (API key billing)". Only for OAuth accounts: API key accounts have no rate limits either.
    if want_quota && penv.auth_kind == Some(AccountAuthKind::Oauth) && account.is_null() && requires_auth {
        bail!(AppError::unauthorized(CODEX_LOGIN_EXPIRED_KEY, CODEX_LOGIN_EXPIRED));
    }
    if want_quota {
        out.quota = Some(codex_quota(&account, &limits));
    } else if let Some(e) = models_error {
        // Only a model query fails on it; a quota check still has its quota
        bail!(AppError::i18n(
            "quota.codexModelsFailed",
            format!("Codex failed to load model list: {e}"),
        )
        .param("cause", e));
    }
    Ok(out)
}

fn parse_codex_skills_rpc(v: &Value, cwd_str: &str) -> Result<Vec<adapters::codex::CodexSkill>> {
    if let Some(e) = v.get("error") {
        // Older Codex builds without `skills/list` return -32601; treat that as an empty skill list.
        if e["code"].as_i64() == Some(-32601) {
            return Ok(vec![]);
        }
        let msg = e["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| e.to_string());
        bail!(AppError::i18n(
            "quota.codexSkillsFailed",
            format!("Codex failed to load skill list: {msg}"),
        )
        .param("cause", msg));
    }
    Ok(adapters::codex::parse_skills(&v["result"], cwd_str))
}

/// Probe Codex skills for a specific cwd and frozen account identity when a session has not launched yet.
pub(crate) async fn codex_skills(
    hub: &Hub,
    cwd: &Path,
    identity: &crate::agents::CommandProbeIdentity,
) -> Result<Vec<adapters::codex::CodexSkill>> {
    let settings = hub.settings.read().unwrap().clone();
    let program = crate::tools::resolve_agent_binary(crate::agents::codex::ID, crate::agents::codex::BINARY_NAMES, &settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::codex::ID))?;
    let codex_id = AgentId::builtin(crate::agents::codex::ID);
    let penv = match identity {
        crate::agents::CommandProbeIdentity::System => ProbeEnv::default(),
        crate::agents::CommandProbeIdentity::Account(aid) => {
            let resolved = hub
                .accounts
                .resolve_exact(&codex_id, aid)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "account.selectedNotFound",
                        format!("Selected account not found: {aid}"),
                    )
                    .param("id", aid.as_str())
                })?;
            ProbeEnv::from_resolved(&resolved)
        }
    };
    let cwd_str = cwd.display().to_string();
    let extra_roots = adapters::codex::extra_skill_roots_for_env(&penv.env);
    let init = json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": adapters::codex::CLIENT_NAME,
                "title": "Yi Console",
                "version": DAEMON_VERSION
            }
        }
    });
    let mut skills_res: Option<Result<Vec<adapters::codex::CodexSkill>>> = None;
    let mut init_err = false;
    converse_in_env(
        crate::agents::codex::ID,
        &program,
        &penv,
        &["app-server"],
        cwd,
        Duration::from_secs(10),
        vec![init],
        |v| {
            let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                return Step::Wait;
            };
            match id {
                1 => {
                    if v.get("error").is_some() {
                        init_err = true;
                        return Step::Done;
                    }
                    let mut msgs = vec![json!({"method": "initialized"})];
                    if extra_roots.is_empty() {
                        msgs.push(json!({
                            "id": 3,
                            "method": "skills/list",
                            "params": {"cwds": [cwd_str]}
                        }));
                    } else {
                        msgs.push(json!({
                            "id": 2,
                            "method": "skills/extraRoots/set",
                            "params": {"extraRoots": extra_roots}
                        }));
                    }
                    Step::Send(msgs)
                }
                2 => Step::Send(vec![json!({
                    "id": 3,
                    "method": "skills/list",
                    "params": {"cwds": [cwd_str], "forceReload": true}
                })]),
                3 => {
                    skills_res = Some(parse_codex_skills_rpc(v, &cwd_str));
                    Step::Done
                }
                _ => Step::Wait,
            }
        },
    )
    .await?;
    if init_err {
        bail!(AppError::i18n(
            "quota.codexInitFailed",
            "Codex initialization failed",
        ));
    }
    skills_res.unwrap_or_else(|| {
        Err(AppError::i18n(
            "quota.codexSkillsEmpty",
            "Codex did not return a skill list",
        )
        .into())
    })
}

pub(crate) fn codex_quota(account: &Value, rl: &Value) -> Value {
    let windows: Vec<QuotaWindow> = ["primary", "secondary"]
        .iter()
        .filter(|k| rl[**k].is_object())
        .map(|k| {
            let w = &rl[*k];
            let (label, label_key, label_params) =
                window_label(w["windowDurationMins"].as_u64().unwrap_or(0));
            QuotaWindow {
                label,
                label_key: Some(label_key.to_string()),
                label_params,
                used_percent: w["usedPercent"].clone(),
                // seconds -> milliseconds
                resets_at: w["resetsAt"]
                    .as_i64()
                    .map(|s| json!(s * 1000))
                    .unwrap_or(Value::Null),
                detail: None,
                detail_i18n: None,
            }
        })
        .collect();
    let missing = rl.is_null();
    QuotaInfo {
        account: json!({"email": account["email"], "plan": account["planType"].as_str().or(rl["planType"].as_str())}),
        windows,
        note: missing.then(|| {
            "No quota information for this account (e.g. API key billing)".to_string()
        }),
        note_detail: missing.then(|| ErrorDetail::new("quota.noQuotaInfo")),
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
    let b = if base.is_empty() {
        "https://api.openai.com/v1"
    } else {
        base
    };
    let url = format!("{b}/models");
    let bearer = format!("Bearer {}", if key.is_empty() { token } else { key });
    fetch_models_count(&url, &[("Authorization", bearer.as_str())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_quota_shape() {
        let x = codex_quota(
            &json!({"email":"a@b","planType":"plus"}),
            &json!({"primary":{"usedPercent":0,"windowDurationMins":300,"resetsAt":1793177589},
                    "secondary":{"usedPercent":63,"windowDurationMins":10080,"resetsAt":1793604850}}),
        );
        assert_eq!(x["windows"][1]["label"], "Weekly");
        assert_eq!(x["windows"][1]["labelKey"], "quota.weekly");
        assert_eq!(x["windows"][1]["resetsAt"], 1793604850000i64);
    }

    #[test]
    fn codex_skills_rpc_handles_result_not_found_and_errors() {
        let ok = json!({
            "id": 3,
            "result": {
                "data": [{
                    "cwd": "/repo",
                    "skills": [{"name": "lint", "description": "Lint code", "path": "/repo/.agents/skills/lint/SKILL.md", "scope": "repo", "enabled": true}]
                }]
            }
        });
        let parsed = parse_codex_skills_rpc(&ok, "/repo").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "lint");

        let unsupported = json!({"id": 3, "error": {"code": -32601, "message": "Method not found"}});
        assert!(parse_codex_skills_rpc(&unsupported, "/repo").unwrap().is_empty());

        let transient = json!({"id": 3, "error": {"code": -32000, "message": "temporary timeout"}});
        let err = parse_codex_skills_rpc(&transient, "/repo").unwrap_err();
        assert!(err.to_string().contains("temporary timeout"));
    }
}
