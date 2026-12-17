//! GitHub Copilot CLI model & quota probes via official ACP and `copilot --headless --stdio` RPCs.

use crate::adapters::acp::AcpDialect;
use crate::agents::common::acp_effort::EffortAcpProbe;
use crate::agents::common::github_copilot_quota::parse_copilot_quota_snapshots;
use crate::agents::common::lsp_rpc::converse_lsp_in_env;
use crate::agents::common::non_empty_str;
use crate::probe::{
    probe_dir, run_acp_probe_args, tool_not_found_err, Probe, ProbeEnv, QuotaInfo, Step,
    MODELS_TIMEOUT, TIMEOUT,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use yi_proto::*;

/// Probe available Copilot models & reasoning efforts via `copilot --acp --stdio`.
pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let dialect = super::dialect::CopilotDialect::new();
    let probe_args = dialect.probe_args();
    let arg_refs: Vec<&str> = probe_args.iter().map(String::as_str).collect();
    run_acp_probe_args(
        super::ID,
        &program,
        &arg_refs,
        dialect.client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        EffortAcpProbe {
            delete_method: None,
        },
    )
    .await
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
        || low.contains("token")
}

/// Probe GitHub Copilot account identity & quota via official `copilot --headless --stdio` SDK RPC
/// (`account.getCurrentAuth` + `account.getQuota`), supporting both AI Credits and legacy Premium Requests.
pub(crate) async fn probe_quota(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Value> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;

    let mut auth_res: Value = Value::Null;
    let mut quota_res: Value = Value::Null;
    let mut auth_err: Option<String> = None;
    let mut quota_err: Option<String> = None;
    let mut got_auth = false;
    let mut got_quota = false;

    converse_lsp_in_env(
        super::ID,
        &program,
        penv,
        &["--headless", "--stdio"],
        &probe_dir(),
        TIMEOUT,
        vec![
            json!({"jsonrpc": "2.0", "id": 1, "method": "account.getCurrentAuth", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "account.getQuota", "params": {}}),
        ],
        |v| {
            let Some(id) = v["id"].as_u64().filter(|_| v.get("method").is_none()) else {
                return Step::Wait;
            };
            match id {
                1 => {
                    if let Some(e) = v.get("error") {
                        auth_err = Some(
                            e["message"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| e.to_string()),
                        );
                    } else {
                        auth_res = v["result"].clone();
                    }
                    got_auth = true;
                }
                2 => {
                    if let Some(e) = v.get("error") {
                        quota_err = Some(
                            e["message"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| e.to_string()),
                        );
                    } else {
                        quota_res = v["result"].clone();
                    }
                    got_quota = true;
                }
                _ => return Step::Wait,
            }
            if got_auth && got_quota {
                Step::Done
            } else {
                Step::Wait
            }
        },
    )
    .await?;

    let auth_info = &auth_res["authInfo"];
    let copilot_user = &auth_info["copilotUser"];
    let live_login = non_empty_str(&auth_res["login"])
        .or_else(|| non_empty_str(&auth_info["login"]))
        .or_else(|| non_empty_str(&copilot_user["login"]));
    let is_authenticated = auth_res["isAuthenticated"].as_bool();
    let plan = non_empty_str(&copilot_user["copilot_plan"]);
    let sku = non_empty_str(&copilot_user["access_type_sku"]);

    if is_authenticated == Some(false) {
        bail!(AppError::unauthorized(
            "account.copilotNotLoggedIn",
            "GitHub Copilot is not signed in; run `copilot login` or sign in via Account Manager",
        ));
    }

    let snaps = if quota_res["quotaSnapshots"]
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        &quota_res["quotaSnapshots"]
    } else if copilot_user["quota_snapshots"]
        .as_object()
        .is_some_and(|m| !m.is_empty())
    {
        &copilot_user["quota_snapshots"]
    } else {
        &Value::Null
    };

    if snaps.is_null() {
        if let Some(msg) = quota_err.or(auth_err) {
            if looks_like_auth_err(&msg) {
                bail!(AppError::unauthorized(
                    "quota.copilotUnauthorized",
                    format!("GitHub Copilot authentication expired or rejected: {msg}"),
                ));
            }
            bail!(AppError::i18n(
                "quota.usageReadFailed",
                format!("Failed to read GitHub Copilot quota: {msg}"),
            )
            .param("cause", msg));
        }
        if live_login.is_none() {
            bail!(AppError::unauthorized(
                "account.copilotNotLoggedIn",
                "GitHub Copilot is not signed in; run `copilot login` or sign in via Account Manager",
            ));
        }
    }

    let display_login = live_login.or(penv.identity.email.as_deref());
    let default_reset = copilot_user
        .get("quota_reset_date_utc")
        .or_else(|| copilot_user.get("quota_reset_date"));
    let slice = parse_copilot_quota_snapshots(snaps, plan, sku, display_login, default_reset);

    Ok(QuotaInfo {
        account: json!({
            "email": slice.identity.map(|s| json!(s)).unwrap_or(Value::Null),
            "plan": slice.plan.map(|s| json!(s)).unwrap_or(Value::Null),
        }),
        windows: slice.windows,
        note: None,
        note_detail: None,
    }
    .to_value())
}
