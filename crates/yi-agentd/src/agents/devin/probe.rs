//! Devin CLI ACP model probe (`devin acp --process-model in-process` with `session/delete`
//! cleanup, reasoning effort discovery, and structured unauthenticated / invalid-key errors).

use crate::adapters::acp::AcpDialect;
use crate::agents::common::acp_effort::EffortAcpProbe;
use crate::probe::{
    run_acp_probe_args, tool_not_found_err, AcpProbeDialect, AcpProbeStep, Probe, ProbeEnv,
    MODELS_TIMEOUT,
};
use anyhow::{bail, Result};
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use yi_proto::{AppError, DaemonSettings, ModelOption};

struct DevinAcpProbe {
    inner: EffortAcpProbe,
    auth_advertised: Arc<AtomicBool>,
}

impl AcpProbeDialect for DevinAcpProbe {
    fn on_initialize(&mut self, result: &Value) {
        if result["authMethods"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        {
            self.auth_advertised.store(true, Ordering::Relaxed);
        }
    }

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
        super::dialect::classify_devin_command_skill(cmd, cwd)
    }
}

fn classify_probe_outcome(
    res: Result<Probe>,
    auth_advertised: bool,
    penv: &ProbeEnv,
) -> Result<Probe> {
    match res {
        Err(e) => {
            let raw = e.to_string();
            let low = raw.to_ascii_lowercase();
            if low.contains("please log in") || low.contains("not logged in") {
                bail!(AppError::unauthorized(
                    "account.devinNotLoggedIn",
                    "Devin is not signed in. Run `devin auth login --force-manual-token-flow --process-model in-process` or configure WINDSURF_API_KEY.",
                ));
            }
            if low.contains("invalid api key")
                || low.contains("api key was rejected")
                || low.contains("authentication failed")
                || low.contains("authentication required")
                || crate::adapters::acp::is_auth_error(&raw)
            {
                let cause = crate::acp_agents::scrub_secrets(&raw, &penv.env);
                bail!(
                    AppError::unauthorized(
                        "account.devinAuthFailed",
                        format!("Devin authentication failed: {cause}"),
                    )
                    .param("cause", cause)
                );
            }
            if e.downcast_ref::<AppError>().is_some() {
                return Err(e);
            }
            let scrubbed = crate::acp_agents::scrub_secrets(&raw, &penv.env);
            if scrubbed != raw {
                bail!("{scrubbed}");
            }
            Err(e)
        }
        Ok(probe) => {
            if probe.models.is_empty() && auth_advertised {
                bail!(AppError::unauthorized(
                    "account.devinNotLoggedIn",
                    "Devin is not signed in. Run `devin auth login --force-manual-token-flow --process-model in-process` or configure WINDSURF_API_KEY.",
                ));
            }
            Ok(probe)
        }
    }
}

pub(crate) async fn probe_models(settings: &DaemonSettings, penv: &ProbeEnv) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(super::ID, super::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(super::ID))?;
    let dialect = super::dialect::DevinDialect::new();
    let probe_args = dialect.probe_args();
    let arg_refs: Vec<&str> = probe_args.iter().map(String::as_str).collect();
    let auth_advertised = Arc::new(AtomicBool::new(false));
    let res = run_acp_probe_args(
        super::ID,
        &program,
        &arg_refs,
        dialect.client_capabilities(),
        penv,
        MODELS_TIMEOUT,
        DevinAcpProbe {
            inner: EffortAcpProbe {
                delete_method: Some("session/delete"),
            },
            auth_advertised: auth_advertised.clone(),
        },
    )
    .await;
    classify_probe_outcome(res, auth_advertised.load(Ordering::Relaxed), penv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{AcpProbe, Step};
    use serde_json::json;

    #[test]
    fn unauthenticated_empty_models_deletes_probe_session_and_returns_not_logged_in() {
        let auth_advertised = Arc::new(AtomicBool::new(false));
        let mut probe = AcpProbe::new(
            "/tmp".into(),
            None,
            DevinAcpProbe {
                inner: EffortAcpProbe {
                    delete_method: Some("session/delete"),
                },
                auth_advertised: auth_advertised.clone(),
            },
        );
        let step1 = probe.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": 1,
                "authMethods": [{"id": "devin-browser", "name": "Devin Browser"}]
            }
        }));
        assert!(matches!(step1, Step::Send(ref ms) if ms[0]["method"] == "session/new"));
        assert!(auth_advertised.load(Ordering::Relaxed));

        let step2 = probe.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "probe-empty-1",
                "configOptions": [{"id": "model", "category": "model", "currentValue": "", "options": []}]
            }
        }));
        assert!(matches!(step2, Step::Drain(d) if d == crate::probe::ACP_COMMANDS_DRAIN));
        match probe.on_drain_elapsed() {
            Step::Send(ms) => {
                assert_eq!(ms.len(), 1);
                assert_eq!(ms[0]["method"], "session/delete");
                assert_eq!(ms[0]["params"]["sessionId"], "probe-empty-1");
            }
            _ => panic!("expected session/delete cleanup after drain timeout"),
        }
        assert!(matches!(
            probe.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            Step::Done
        ));

        let Err(err) = classify_probe_outcome(
            Ok(probe.out),
            auth_advertised.load(Ordering::Relaxed),
            &ProbeEnv::default(),
        ) else {
            panic!("expected unauthenticated error");
        };
        let app_err = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app_err.detail.as_ref().expect("detail").key,
            "account.devinNotLoggedIn"
        );
    }

    #[test]
    fn invalid_api_key_returns_scrubbed_devin_auth_failed_with_cause_param() {
        let secret = "sk-ws-secret-invalid-999";
        let mut penv = ProbeEnv::default();
        penv.env.insert("WINDSURF_API_KEY".into(), secret.into());

        let Err(err) = classify_probe_outcome(
            Err(anyhow::anyhow!(
                "Authentication failed: key {secret} was rejected by the Windsurf API server: invalid api key"
            )),
            true,
            &penv,
        ) else {
            panic!("expected auth failure error");
        };
        let app_err = err.downcast_ref::<AppError>().expect("AppError");
        let detail = app_err.detail.as_ref().expect("detail");
        assert_eq!(detail.key, "account.devinAuthFailed");
        let cause = detail
            .params
            .get("cause")
            .and_then(|v| v.as_str())
            .expect("cause param must be populated");
        assert!(!cause.is_empty());
        assert!(!cause.contains(secret), "secret leaked in cause: {cause}");
        assert!(!app_err.message.contains(secret));
    }

    #[test]
    fn authenticated_session_parses_models_efforts_and_deletes_session() {
        let auth_advertised = Arc::new(AtomicBool::new(false));
        let mut probe = AcpProbe::new(
            "/tmp".into(),
            None,
            DevinAcpProbe {
                inner: EffortAcpProbe {
                    delete_method: Some("session/delete"),
                },
                auth_advertised: auth_advertised.clone(),
            },
        );
        let _ = probe.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": 1,
                "authMethods": [{"id": "devin-browser"}]
            }
        }));
        let step = probe.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "probe-ok-1",
                "configOptions": [
                    {
                        "id": "model",
                        "category": "model",
                        "currentValue": "devin-opus",
                        "options": [
                            {"value": "devin-sonnet", "name": "Devin Sonnet"},
                            {"value": "devin-opus", "name": "Devin Opus"}
                        ]
                    },
                    {
                        "id": "thought_level",
                        "category": "thought_level",
                        "currentValue": "medium",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "medium", "name": "Medium"},
                            {"value": "high", "name": "High"}
                        ]
                    }
                ]
            }
        }));
        // Without pre-received commands, probe enters brief drain before deleting the session.
        assert!(matches!(step, Step::Drain(d) if d == crate::probe::ACP_COMMANDS_DRAIN));

        // Receiving realistic Devin `available_commands_update` during drain classifies entries
        // and immediately transitions to `session/delete`.
        let del_step = probe.on_message(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [
                        {
                            "name": "plan",
                            "description": "Switch to plan mode",
                            "_meta": {"cognition.ai/category": "Session"}
                        },
                        {
                            "name": "compact",
                            "description": "Compact context",
                            "_meta": {"cognition.ai/category": "Session"}
                        },
                        {
                            "name": "declarative-repo-setup",
                            "description": "Bundled repo setup skill",
                            "_meta": {"cognition.ai/category": "Skills"}
                        },
                        {
                            "name": "kiro:windows-remote",
                            "description": "Host cross-tool skill",
                            "_meta": {
                                "cognition.ai/category": "Skills",
                                "cognition.ai/sourcePath": "/nonexistent/home/.kiro/skills/windows-remote/SKILL.md"
                            }
                        }
                    ]
                }
            }
        }));
        assert!(matches!(
            del_step,
            Step::Send(ref ms) if ms.len() == 1
                && ms[0]["method"] == "session/delete"
                && ms[0]["params"]["sessionId"] == "probe-ok-1"
        ));
        assert!(matches!(
            probe.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            Step::Done
        ));

        let res = classify_probe_outcome(
            Ok(probe.out),
            auth_advertised.load(Ordering::Relaxed),
            &ProbeEnv::default(),
        )
        .unwrap();
        assert_eq!(res.models.len(), 2);
        // Active model promoted to index 0 with efforts populated
        assert_eq!(res.models[0].id, "devin-opus");
        assert_eq!(res.models[0].efforts, vec!["low", "medium", "high"]);
        assert_eq!(res.models[0].default_effort, "medium");
        assert!(res
            .authoritative_efforts
            .as_ref()
            .is_some_and(|s| s.contains("devin-opus")));

        // Verify raw pre-filter Devin command classification before cold-cache filtering.
        assert_eq!(res.commands.len(), 4);
        let raw_summary: Vec<(&str, Option<&str>, Option<&str>)> = res
            .commands
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            raw_summary,
            vec![
                ("plan", None, None),
                ("compact", None, None),
                ("declarative-repo-setup", Some("skill"), Some("system")),
                ("kiro:windows-remote", Some("skill"), Some("user")),
            ]
        );

        // Verify cold-cache filtering keeps built-ins + system skills and drops user/namespaced skills.
        let cached = crate::skills::filter_cacheable_builtin_commands(&res.commands);
        let cached_summary: Vec<(&str, Option<&str>, Option<&str>)> = cached
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            cached_summary,
            vec![
                ("plan", None, None),
                ("compact", None, None),
                ("declarative-repo-setup", Some("skill"), Some("system")),
            ]
        );
    }

    #[test]
    fn probe_with_pre_received_commands_deletes_immediately_and_without_commands_deletes_on_drain_timeout() {
        // Path A: available_commands_update arrives BEFORE session/new result -> immediate session/delete
        let auth_a = Arc::new(AtomicBool::new(false));
        let mut probe_a = AcpProbe::new(
            "/tmp/probe-a".into(),
            None,
            DevinAcpProbe {
                inner: EffortAcpProbe {
                    delete_method: Some("session/delete"),
                },
                auth_advertised: auth_a,
            },
        );
        let _ = probe_a.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": 1, "authMethods": [{"id": "devin-browser"}]}
        }));
        assert!(matches!(
            probe_a.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            {
                                "name": "compact",
                                "description": "Compact context",
                                "_meta": {"cognition.ai/category": "Session"}
                            }
                        ]
                    }
                }
            })),
            Step::Wait
        ));
        let step_a = probe_a.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "probe-pre-1",
                "configOptions": [{
                    "id": "model",
                    "category": "model",
                    "currentValue": "devin-sonnet",
                    "options": [{"value": "devin-sonnet", "name": "Devin Sonnet"}]
                }]
            }
        }));
        assert!(matches!(
            step_a,
            Step::Send(ref ms) if ms.len() == 1
                && ms[0]["method"] == "session/delete"
                && ms[0]["params"]["sessionId"] == "probe-pre-1"
        ));
        assert_eq!(probe_a.out.commands.len(), 1);
        assert_eq!(probe_a.out.commands[0].name, "compact");

        // Path B: no available_commands_update arrives -> Step::Drain -> on_drain_elapsed() -> session/delete
        let auth_b = Arc::new(AtomicBool::new(false));
        let mut probe_b = AcpProbe::new(
            "/tmp/probe-b".into(),
            None,
            DevinAcpProbe {
                inner: EffortAcpProbe {
                    delete_method: Some("session/delete"),
                },
                auth_advertised: auth_b,
            },
        );
        let _ = probe_b.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": 1, "authMethods": [{"id": "devin-browser"}]}
        }));
        let step_b = probe_b.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "probe-timeout-1",
                "configOptions": [{
                    "id": "model",
                    "category": "model",
                    "currentValue": "devin-sonnet",
                    "options": [{"value": "devin-sonnet", "name": "Devin Sonnet"}]
                }]
            }
        }));
        assert!(matches!(step_b, Step::Drain(d) if d == crate::probe::ACP_COMMANDS_DRAIN));
        let del_b = probe_b.on_drain_elapsed();
        assert!(matches!(
            del_b,
            Step::Send(ref ms) if ms.len() == 1
                && ms[0]["method"] == "session/delete"
                && ms[0]["params"]["sessionId"] == "probe-timeout-1"
        ));
        assert!(matches!(
            probe_b.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})),
            Step::Done
        ));
        assert!(probe_b.out.commands.is_empty());
    }

    #[test]
    fn classify_probe_outcome_maps_login_401_and_scrubs_generic_errors() {
        let secret = "sk-ws-probe-secret-777";
        let mut penv = ProbeEnv::default();
        penv.env.insert("WINDSURF_API_KEY".into(), secret.into());

        // "Please log in" error -> account.devinNotLoggedIn
        let Err(err_login) = classify_probe_outcome(
            Err(anyhow::anyhow!("Please log in to use Devin (key={secret})")),
            true,
            &penv,
        ) else {
            panic!("expected login error");
        };
        let app_login = err_login.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(
            app_login.detail.as_ref().expect("detail").key,
            "account.devinNotLoggedIn"
        );
        assert!(!app_login.message.contains(secret));

        // 401 Unauthorized (matched via is_auth_error) -> account.devinAuthFailed with scrubbed cause
        let Err(err_401) = classify_probe_outcome(
            Err(anyhow::anyhow!("HTTP 401 Unauthorized for token {secret}")),
            true,
            &penv,
        ) else {
            panic!("expected auth error");
        };
        let app_401 = err_401.downcast_ref::<AppError>().expect("AppError");
        let det_401 = app_401.detail.as_ref().expect("detail");
        assert_eq!(det_401.key, "account.devinAuthFailed");
        let cause = det_401.params["cause"].as_str().unwrap_or("");
        assert!(cause.contains("[REDACTED]"), "{cause}");
        assert!(!cause.contains(secret), "{cause}");

        // Non-auth proxy error echoing secret -> scrubbed error with zero plaintext key
        let Err(err_proxy) = classify_probe_outcome(
            Err(anyhow::anyhow!("proxy gateway 502 with header {secret}")),
            true,
            &penv,
        ) else {
            panic!("expected proxy error");
        };
        let msg_proxy = err_proxy.to_string();
        assert!(msg_proxy.contains("[REDACTED]"), "{msg_proxy}");
        assert!(!msg_proxy.contains(secret), "{msg_proxy}");
    }
}
