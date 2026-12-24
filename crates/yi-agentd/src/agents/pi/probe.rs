//! Pi Coding Agent RPC model probe and ChatGPT OAuth Wham subscription quota probe.

use crate::adapters;
use crate::agents::common::chatgpt_wham::{fetch_chatgpt_wham_usage, UsageSlice};
use crate::probe::{
    converse_in_env, probe_dir, tool_not_found_err, Probe, ProbeEnv, QuotaInfo, Step,
    MODELS_TIMEOUT,
};
use crate::util::now_ms;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::time::Duration;
use yi_proto::*;

/// Pi: launch an ephemeral `pi --mode rpc --no-session` process to fetch available models and
/// built-in slash commands in a single round-trip without leaving a session file.
pub(crate) async fn pi_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::pi::ID, crate::agents::pi::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::pi::ID))?;
    let mut out = Probe::default();
    let req_models = json!({"id": "probe-models", "type": "get_available_models"});
    let req_cmds = json!({"id": "probe-commands", "type": "get_commands"});
    let (mut got_models, mut got_cmds) = (false, false);
    converse_in_env(
        crate::agents::pi::ID,
        &program,
        penv,
        &["--mode", "rpc", "--no-session"],
        &probe_dir(),
        MODELS_TIMEOUT,
        vec![req_models, req_cmds],
        |v| {
            if v["type"] == "response" {
                match v["id"].as_str() {
                    Some("probe-models") => {
                        if v["success"].as_bool() == Some(true) {
                            out.models = adapters::pi::parse_models(&v["data"]["models"]);
                        }
                        got_models = true;
                    }
                    Some("probe-commands") => {
                        if v["success"].as_bool() == Some(true) {
                            out.commands = adapters::pi::parse_commands(&v["data"]["commands"]).0;
                        }
                        got_cmds = true;
                    }
                    _ => {}
                }
                if got_models && got_cmds {
                    return Step::Done;
                }
            }
            Step::Wait
        },
    )
    .await?;
    Ok(out)
}

async fn refresh_pi_bearer_token(settings: &DaemonSettings, provider_id: &str) -> Option<String> {
    let prog = crate::tools::resolve_agent_binary(crate::agents::pi::ID, crate::agents::pi::BINARY_NAMES, settings)?;
    let args = vec![
        "auth".to_string(),
        "print-bearer-token".to_string(),
        "--provider".to_string(),
        provider_id.to_string(),
    ];
    let mut cmd: tokio::process::Command = adapters::std_command(&prog, &args).into();
    crate::proctree::prepare(&mut cmd);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let child = crate::proctree::spawn(cmd).ok()?;
    let _tree = crate::proctree::Tree::attach(&child);
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!tok.is_empty()).then_some(tok)
}

pub(crate) fn build_pi_quota(
    chatgpt: Option<Result<UsageSlice>>,
    providers_label: Option<String>,
    has_any_auth: bool,
) -> Result<Value> {
    if let Some(res) = chatgpt {
        let slice = res?;
        if !slice.windows.is_empty() {
            return Ok(QuotaInfo {
                account: json!({
                    "plan": slice.plan.map(|s| json!(s)).unwrap_or(Value::Null),
                    "email": slice.identity.map(|s| json!(s)).unwrap_or(Value::Null),
                }),
                windows: slice.windows,
                note: None,
                note_detail: None,
            }
            .to_value());
        }
    }
    let (note, note_detail) = if has_any_auth {
        (
            Some("Connected via API key or third-party providers (no ChatGPT OAuth subscription quota)".to_string()),
            Some(ErrorDetail::new("quota.piApiKeyOnlyNote")),
        )
    } else {
        (
            Some("No Pi providers connected yet; open Account Manager to sign in or add an API key".to_string()),
            Some(ErrorDetail::new("quota.piNotConnected")),
        )
    };
    Ok(QuotaInfo {
        account: json!({
            "plan": providers_label.map(|s| json!(s)).unwrap_or(Value::Null),
            "email": Value::Null,
        }),
        windows: vec![],
        note,
        note_detail,
    }
    .to_value())
}

/// Probe Pi quota: when `~/.pi/agent/auth.json` holds an `openai-codex` OAuth credential,
/// query ChatGPT's subscription rate-limit windows; otherwise return a connected-providers summary note.
pub(crate) async fn pi_account(settings: &DaemonSettings) -> Result<Value> {
    let (creds, env_vars, providers_label, chatgpt_oauth) = tokio::task::spawn_blocking(|| {
        let auth = super::provider_auth::pi_auth_path();
        let creds = super::provider_auth::read_pi_credentials(&auth);
        let env_vars = super::provider_auth::pi_detected_env_vars();
        let providers_label = super::provider_auth::pi_tool_summary_from_file(&auth).1;
        let chatgpt_oauth = super::provider_auth::read_pi_chatgpt_oauth(&auth);
        (creds, env_vars, providers_label, chatgpt_oauth)
    })
    .await?;

    let has_any_auth = !creds.is_empty() || !env_vars.is_empty();
    let chatgpt_res = if let Some((pid, mut oauth, expires)) = chatgpt_oauth {
        if expires > 0 && expires <= now_ms() + 60_000 {
            if let Some(refreshed) = refresh_pi_bearer_token(settings, &pid).await {
                oauth.access = refreshed;
            }
        }
        match tokio::task::spawn_blocking(move || fetch_chatgpt_wham_usage(&oauth)).await {
            Ok(res) => Some(res),
            Err(e) => Some(Err(anyhow!("ChatGPT quota task failed: {e}"))),
        }
    } else {
        None
    };
    build_pi_quota(chatgpt_res, providers_label, has_any_auth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::common::chatgpt_wham::parse_chatgpt_wham_usage;

    #[test]
    fn pi_quota_handles_chatgpt_oauth_errors_and_fallbacks() {
        let cg = parse_chatgpt_wham_usage(
            &json!({
                "plan_type": "pro",
                "email": "pi@example.com",
                "rate_limit": {
                    "primary_window": { "used_percent": 15, "limit_window_seconds": 18000, "reset_at": 1796990000_i64 },
                    "secondary_window": { "used_percent": 40, "limit_window_seconds": 604800, "reset_at": 1797500000_i64 }
                }
            }),
            None,
        );
        let ok_q =
            build_pi_quota(Some(Ok(cg)), Some("OpenAI Codex (ChatGPT)".into()), true).unwrap();
        assert_eq!(ok_q["windows"].as_array().unwrap().len(), 2);
        assert_eq!(ok_q["account"]["plan"], json!("ChatGPT Pro"));
        assert_eq!(ok_q["account"]["email"], json!("pi@example.com"));
        assert!(ok_q["note"].is_null());

        assert!(
            build_pi_quota(Some(Err(anyhow!("401 unauthorized"))), Some("OpenAI".into()), true)
                .is_err()
        );

        let api_only = build_pi_quota(None, Some("Anthropic, DeepSeek".into()), true).unwrap();
        assert_eq!(api_only["windows"].as_array().unwrap().len(), 0);
        assert_eq!(api_only["account"]["plan"], json!("Anthropic, DeepSeek"));
        assert_eq!(api_only["noteDetail"]["key"], json!("quota.piApiKeyOnlyNote"));

        let empty = build_pi_quota(None, None, false).unwrap();
        assert_eq!(empty["noteDetail"]["key"], json!("quota.piNotConnected"));
    }
}
