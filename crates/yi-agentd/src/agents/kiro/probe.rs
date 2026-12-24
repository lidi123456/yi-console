//! Kiro CLI ACP model/quota probe dialect (v3 `_kiro/account/getUsage` + v2 fallback) and `whoami` email lookup.

use crate::adapters;
use crate::adapters::acp::AcpDialect;
use crate::probe::{
    fmt_num, rpc_error_message, run_acp_probe, tool_not_found_err, AcpProbeDialect, AcpProbeStep,
    Probe, ProbeEnv, QuotaInfo, QuotaWindow, MODELS_TIMEOUT, TIMEOUT,
};
use anyhow::Result;
use serde_json::{json, Value};
use yi_proto::*;

fn is_kiro_unsupported_method(v: &Value) -> bool {
    let Some(e) = v.get("error") else {
        return false;
    };
    if e["code"].as_i64() == Some(-32601) {
        return true;
    }
    let details = e["data"]["details"].as_str().unwrap_or("");
    let msg = e["message"].as_str().unwrap_or("");
    details.contains("PersistenceClassification")
        || details.contains("Unknown method")
        || msg.to_ascii_lowercase().contains("method not found")
}

pub(crate) struct KiroAcpProbe {
    want_quota: bool,
    v3: bool,
    tried_v3: bool,
    tried_v2: bool,
}

impl KiroAcpProbe {
    pub(crate) fn new(want_quota: bool) -> Self {
        Self {
            want_quota,
            v3: false,
            tried_v3: false,
            tried_v2: false,
        }
    }

    fn send_v3_usage(&mut self) -> AcpProbeStep {
        self.tried_v3 = true;
        AcpProbeStep::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "_kiro/account/getUsage",
            "params": {}
        })])
    }

    fn send_v2_usage(&mut self, sid: &str) -> AcpProbeStep {
        self.tried_v2 = true;
        AcpProbeStep::Send(vec![json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "_kiro.dev/commands/execute",
            "params": {"sessionId": sid, "command": {"command": "usage", "args": {}}}
        })])
    }

    fn handle_usage_result(
        &self,
        r: &Value,
        out: &mut Probe,
        error: &mut Option<String>,
    ) -> AcpProbeStep {
        if r["success"].as_bool() == Some(false) && r["data"].is_null() {
            let msg = r["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("Failed to retrieve Kiro usage information");
            *error = Some(msg.to_string());
        } else {
            out.quota = Some(kiro_quota(r));
        }
        AcpProbeStep::Finish
    }
}

impl AcpProbeDialect for KiroAcpProbe {
    fn on_initialize(&mut self, result: &Value) {
        self.v3 = result["agentCapabilities"]["_meta"]["kiro"].is_object();
    }

    fn after_auth(&mut self) -> Option<AcpProbeStep> {
        if self.want_quota && self.v3 {
            // Kiro v3 (3.x KAS) removed `_kiro.dev/commands/execute` and exposes `_kiro/account/getUsage` without needing a session.
            Some(self.send_v3_usage())
        } else {
            None
        }
    }

    fn record_session_new_error(&self) -> bool {
        self.want_quota
    }

    fn on_session_ready(&mut self, sid: &str, _result: &Value, _out: &mut Probe) -> AcpProbeStep {
        if self.want_quota {
            self.send_v2_usage(sid)
        } else {
            AcpProbeStep::Finish
        }
    }

    fn on_custom_response(
        &mut self,
        id: u64,
        sid: &str,
        msg: &Value,
        out: &mut Probe,
        error: &mut Option<String>,
    ) -> AcpProbeStep {
        let r = &msg["result"];
        match id {
            3 => {
                if msg.get("error").is_some() {
                    if !self.tried_v3 && is_kiro_unsupported_method(msg) {
                        return self.send_v3_usage();
                    }
                    *error = rpc_error_message(msg);
                    return AcpProbeStep::Finish;
                }
                self.handle_usage_result(r, out, error)
            }
            5 => {
                if msg.get("error").is_some() {
                    if is_kiro_unsupported_method(msg) {
                        if !self.tried_v2 {
                            return if sid.is_empty() {
                                AcpProbeStep::RequestNewSession
                            } else {
                                self.send_v2_usage(sid)
                            };
                        }
                        *error = rpc_error_message(msg);
                        return AcpProbeStep::Finish;
                    }
                    // The server recognized `_kiro/account/getUsage`, so it speaks v3; clean up any session created earlier.
                    self.v3 = true;
                    *error = rpc_error_message(msg);
                    return AcpProbeStep::Finish;
                }
                self.v3 = true;
                self.handle_usage_result(r, out, error)
            }
            _ => AcpProbeStep::Wait,
        }
    }

    fn on_notification(&mut self, method: &str, params: &Value, out: &mut Probe) {
        if method == "_kiro.dev/commands/available" {
            let parsed = crate::adapters::acp::parse_kiro_protocol_commands(params);
            if !parsed.is_empty() {
                out.commands = parsed;
            }
        }
    }

    fn delete_session_method(&self) -> Option<&'static str> {
        self.v3.then_some("_kiro/session/delete")
    }

    fn drain_commands_on_finish(&self) -> bool {
        !self.want_quota
    }
}

pub(crate) async fn probe_acp(
    settings: &DaemonSettings,
    penv: &ProbeEnv,
    want_quota: bool,
) -> Result<Probe> {
    let program = crate::tools::resolve_agent_binary(crate::agents::kiro::ID, crate::agents::kiro::BINARY_NAMES, settings)
        .ok_or_else(|| tool_not_found_err(crate::agents::kiro::ID))?;
    let timeout = if want_quota { TIMEOUT } else { MODELS_TIMEOUT };
    run_acp_probe(
        crate::agents::kiro::ID,
        &program,
        crate::adapters::acp::KiroDialect::new().acp_arg(),
        crate::adapters::acp::KiroDialect::new().client_capabilities(),
        penv,
        timeout,
        KiroAcpProbe::new(want_quota),
    )
    .await
}

pub(crate) fn kiro_quota(r: &Value) -> Value {
    let d = &r["data"];
    let reset = match &d["billingCycleReset"] {
        Value::String(s) if s.is_empty() || s.eq_ignore_ascii_case("unknown") => Value::Null,
        v => v.clone(),
    };
    let windows: Vec<QuotaWindow> = d["usageBreakdowns"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|b| {
            let (label, label_key) = match b["displayName"].as_str().filter(|s| !s.is_empty()) {
                Some(name) => (name.to_string(), None),
                None => ("Usage".to_string(), Some("quota.usage".to_string())),
            };
            let used_f = b["used"].as_f64().unwrap_or(0.0);
            let limit_f = b["limit"].as_f64().unwrap_or(0.0);
            let has_limit = b["hasLimit"].as_bool().unwrap_or(true);
            let used = fmt_num(used_f);
            let (detail, detail_i18n) = if has_limit {
                (Some(format!("{used} / {}", fmt_num(limit_f))), None)
            } else {
                (
                    Some(format!("{used} / Unlimited")),
                    Some(ErrorDetail::new("quota.usedOfUnlimited").param("used", used)),
                )
            };
            let used_percent = if !b["percentage"].is_null() {
                b["percentage"].clone()
            } else if has_limit && limit_f > 0.0 {
                json!((used_f / limit_f * 1000.0).round() / 10.0)
            } else {
                Value::Null
            };
            QuotaWindow {
                label,
                label_key,
                label_params: None,
                used_percent,
                resets_at: reset.clone(),
                detail,
                detail_i18n,
            }
        })
        .collect();
    let note = if r.is_null() || d.is_null() {
        r["message"].as_str().map(str::to_string)
    } else {
        None
    };
    let plan = d["planName"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
    QuotaInfo {
        account: json!({"plan": plan}),
        windows,
        note,
        note_detail: None,
    }
    .to_value()
}

/// The signed-in email from `kiro-cli whoami --format json` (first line `{"accountType", "email", "region", "startUrl"}`,
/// followed by the profile as plain text); Kiro's login rows don't hold it.
pub(crate) async fn kiro_whoami_email(settings: &DaemonSettings, penv: &ProbeEnv) -> Option<String> {
    let program = crate::tools::resolve_agent_binary(crate::agents::kiro::ID, crate::agents::kiro::BINARY_NAMES, settings)?;
    let args = ["whoami".to_string(), "--format".to_string(), "json".to_string()];
    let mut cmd: tokio::process::Command = adapters::std_command(&program, &args).into();
    for k in &penv.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &penv.env {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let out = tokio::time::timeout(TIMEOUT, crate::proctree::output(cmd))
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(text.lines().find(|l| l.trim_start().starts_with('{'))?).ok()?;
    v["email"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{AcpProbe, Step};

    #[test]
    fn kiro_quota_shape() {
        let k = kiro_quota(&json!({"success":true,"data":{"planName":"KIRO PRO","billingCycleReset":"2026-11-01",
            "usageBreakdowns":[{"displayName":"Credits","used":987.76,"limit":1000.0,"percentage":98.776,"hasLimit":true}]}}));
        assert_eq!(k["windows"][0]["detail"], "987.76 / 1000");
        assert_eq!(k["account"]["plan"], "KIRO PRO");
    }

    #[test]
    fn kiro_v3_quota_uses_account_get_usage_without_creating_session() {
        let mut st = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(true));
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "sessionCapabilities": {"delete": {}},
                    "_meta": {"kiro": {"extensionMethods": ["_kiro/session/delete"]}}
                }
            }
        })) else {
            panic!("expected _kiro/account/getUsage request");
        };
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], 5);
        assert_eq!(msgs[0]["method"], "_kiro/account/getUsage");

        let step = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": {
                "success": true,
                "message": "Plan: KIRO PRO | 1 usage breakdowns",
                "data": {
                    "planName": "KIRO PRO",
                    "billingCycleReset": "2027-01-01",
                    "usageBreakdowns": [{
                        "displayName": "Credits",
                        "used": 121.47,
                        "limit": 1000,
                        "percentage": 12,
                        "hasLimit": true
                    }]
                }
            }
        }));
        assert!(matches!(step, Step::Done));
        assert!(st.error.is_none());
        let q = st.out.quota.expect("quota");
        assert_eq!(q["account"]["plan"], "KIRO PRO");
        assert_eq!(q["windows"][0]["detail"], "121.47 / 1000");
        assert_eq!(q["windows"][0]["usedPercent"], 12);
        assert_eq!(q["windows"][0]["resetsAt"], "2027-01-01");
    }

    #[test]
    fn kiro_v2_quota_uses_commands_execute_and_falls_back_to_v3_when_unclassified() {
        let mut st = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(true));
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": 1, "agentCapabilities": {}}
        })) else {
            panic!("expected session/new");
        };
        assert_eq!(msgs[0]["method"], "session/new");

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {"sessionId": "sid-v2", "models": {"availableModels": [{"modelId": "auto"}]}}
        })) else {
            panic!("expected _kiro.dev/commands/execute");
        };
        assert_eq!(msgs[0]["method"], "_kiro.dev/commands/execute");
        assert_eq!(msgs[0]["params"]["sessionId"], "sid-v2");

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": {"details": "[PersistenceClassification] Ext method \"_kiro.dev/commands/execute\" has no persistence classification."}
            }
        })) else {
            panic!("expected fallback to _kiro/account/getUsage");
        };
        assert_eq!(msgs[0]["id"], 5);
        assert_eq!(msgs[0]["method"], "_kiro/account/getUsage");

        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": {
                "success": true,
                "data": {
                    "planName": "KIRO PRO",
                    "billingCycleReset": "Unknown",
                    "usageBreakdowns": [{"displayName": "Credits", "used": 10, "limit": 100, "percentage": 10, "hasLimit": true}]
                }
            }
        })) else {
            panic!("expected _kiro/session/delete cleanup after v2->v3 fallback");
        };
        assert_eq!(msgs[0]["id"], 4);
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "sid-v2");
        assert!(matches!(
            st.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})),
            Step::Done
        ));
        let q = st.out.quota.expect("quota");
        assert_eq!(q["windows"][0]["detail"], "10 / 100");
        assert!(q["windows"][0]["resetsAt"].is_null());

        let mut st_err = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(true));
        let _ = st_err.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {}}}));
        let _ = st_err.on_message(&json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "sid-v2-err"}}));
        let _ = st_err.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {"code": -32603, "message": "Internal error", "data": {"details": "[PersistenceClassification] unknown"}}
        }));
        let Step::Send(msgs) = st_err.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": {"code": -32000, "message": "Token expired", "data": {"details": "", "message": "   "}}
        })) else {
            panic!("expected _kiro/session/delete cleanup after v2->v3 fallback error");
        };
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "sid-v2-err");
        assert_eq!(st_err.error.as_deref(), Some("Token expired"));
        assert!(matches!(
            st_err.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})),
            Step::Done
        ));
    }

    #[test]
    fn kiro_v3_fallback_to_v2_and_cleanup_on_models_and_errors() {
        let mut st = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(true));
        let _ = st.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"_meta": {"kiro": {}}}}}));
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": {"code": -32601, "message": "Method not found"}
        })) else {
            panic!("expected fallback session/new");
        };
        assert_eq!(msgs[0]["method"], "session/new");
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {"sessionId": "sess_tmp"}
        })) else {
            panic!("expected v2 execute");
        };
        assert_eq!(msgs[0]["method"], "_kiro.dev/commands/execute");
        let Step::Send(msgs) = st.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {"success": true, "message": "Your plan is managed by admin"}
        })) else {
            panic!("expected _kiro/session/delete cleanup");
        };
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert_eq!(msgs[0]["params"]["sessionId"], "sess_tmp");
        assert!(matches!(
            st.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})),
            Step::Done
        ));
        assert!(st.error.is_none());
        assert_eq!(st.out.quota.unwrap()["note"], "Your plan is managed by admin");

        let mut unauth = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(true));
        let _ = unauth.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {}}}));
        let step = unauth.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32000, "message": "Authentication required. Not logged in."}
        }));
        assert!(matches!(step, Step::Done));
        assert!(unauth.error.as_deref().unwrap().contains("Authentication required"));

        let mut fail = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(true));
        let _ = fail.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"_meta": {"kiro": {}}}}}));
        let step = fail.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "result": {"success": false, "message": "Failed to retrieve usage information: token expired"}
        }));
        assert!(matches!(step, Step::Done));
        assert!(fail.out.quota.is_none());
        assert!(fail.error.as_deref().unwrap().contains("token expired"));

        let mut models_probe = AcpProbe::new("/tmp/probe".into(), None, KiroAcpProbe::new(false));
        let Step::Send(msgs) = models_probe.on_message(&json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"_meta": {"kiro": {}}}}})) else {
            panic!("expected session/new for models");
        };
        assert_eq!(msgs[0]["method"], "session/new");
        let step = models_probe.on_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "sessionId": "sess_models",
                "configOptions": [{
                    "id": "model",
                    "options": [{"value": "claude-opus-5.5", "name": "claude-opus-5.5"}]
                }]
            }
        }));
        assert!(
            matches!(step, Step::Drain(d) if d == crate::probe::ACP_COMMANDS_DRAIN),
            "expected pre-delete command drain for Kiro v3 models probe"
        );
        // Empty or hidden/local-only notification must not pull in host skills or terminate drain early.
        assert!(matches!(
            models_probe.on_message(&json!({
                "jsonrpc": "2.0",
                "method": "_kiro.dev/commands/available",
                "params": {
                    "commands": [
                        {"name": "hidden-cmd", "description": "Hidden", "meta": {"hidden": true}},
                        {"name": "local-cmd", "description": "Local", "meta": {"local": true}}
                    ]
                }
            })),
            Step::Wait
        ));
        assert!(models_probe.out.commands.is_empty());
        // Real protocol commands immediately end the drain and trigger `_kiro/session/delete`.
        let Step::Send(msgs) = models_probe.on_message(&json!({
            "jsonrpc": "2.0",
            "method": "_kiro.dev/commands/available",
            "params": {
                "commands": [
                    {"name": "/model", "description": "Switch model", "meta": {"hint": "[id]"}}
                ]
            }
        })) else {
            panic!("expected _kiro/session/delete after commands arrived");
        };
        assert_eq!(msgs[0]["method"], "_kiro/session/delete");
        assert!(matches!(
            models_probe.on_message(&json!({"jsonrpc": "2.0", "id": 4, "result": {"success": true}})),
            Step::Done
        ));
        assert_eq!(models_probe.out.models.len(), 1);
        assert_eq!(models_probe.out.models[0].id, "claude-opus-5.5");
        assert_eq!(models_probe.out.commands.len(), 1);
        assert_eq!(models_probe.out.commands[0].name, "model");
        assert_eq!(models_probe.out.commands[0].hint, "[id]");

        let unk = kiro_quota(&json!({"success": true, "data": {"planName": "Unknown", "billingCycleReset": "Unknown", "usageBreakdowns": []}}));
        assert!(unk["account"]["plan"].is_null());
    }
}
