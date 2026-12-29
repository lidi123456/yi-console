//! RPC dispatch for agent detection, models, quotas, accounts, and provider authentication.

use super::{acp_agents, agents, parse_agent_param, parse_optional_agent_param, raw_agent_or_tool, s, tools};
use crate::hub::Hub;
use anyhow::Result;
use yi_proto::*;
use serde_json::{json, Value};
use std::sync::Arc;

/// Resolve masked ("********") API credentials for `agents.accounts.test` only when `base_url`
/// matches the saved account configuration, preventing secret transplantation to a different URL.
pub(super) fn resolve_account_test_config(
    cfg: &mut ApiKeyConfig,
    saved: Option<&ApiKeyConfig>,
) -> Result<()> {
    let has_masked = cfg.api_key == "********"
        || cfg.auth_token == "********"
        || cfg.extra_env.values().any(|v| v == "********");
    if !has_masked {
        return Ok(());
    }
    let Some(saved) = saved else {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Please enter an API Key or Auth Token",
        )
        .into());
    };
    if saved.base_url.trim() != cfg.base_url.trim() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Base URL changed; please re-enter the API Key or Auth Token",
        )
        .into());
    }
    let extra_env_mutated = cfg.extra_env.iter().any(|(raw_k, v)| {
        let k = raw_k.trim();
        if k.is_empty() || v == "********" {
            return false;
        }
        saved.extra_env.get(k).map(String::as_str) != Some(v.as_str())
    });
    if extra_env_mutated {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "account.missingApiKeyOrToken",
            "Environment overrides changed; please re-enter the API Key or Auth Token",
        )
        .into());
    }
    if cfg.api_key == "********" {
        cfg.api_key = saved.api_key.clone();
    }
    if cfg.auth_token == "********" {
        cfg.auth_token = saved.auth_token.clone();
    }
    for (k, v) in &mut cfg.extra_env {
        if v == "********" {
            *v = saved.extra_env.get(k).cloned().unwrap_or_default();
        }
    }
    Ok(())
}

pub(super) async fn dispatch(
    hub: &Arc<Hub>,
    method: &str,
    p: Value,
) -> Result<Value> {
    use methods::*;
    Ok(match method {
        AGENTS_DETECT => {
            let hub2 = hub.clone();
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    crate::tools::fix_path();
                    agents(&hub2, true)
                })
                .await?,
            )?
        }
        TOOLS_DETECT => {
            let hub2 = hub.clone();
            // Rebuild PATH first so tools installed after the daemon started are found
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    crate::tools::fix_path();
                    tools(&hub2, true)
                })
                .await?,
            )?
        }
        ACP_AGENTS => {
            let hub2 = hub.clone();
            serde_json::to_value(
                tokio::task::spawn_blocking(move || {
                    crate::tools::fix_path();
                    acp_agents(&hub2, true)
                })
                .await?,
            )?
        }
        AGENTS_CUSTOM_TEST | ACP_TEST => {
            let raw = p
                .get("config")
                .or_else(|| p.get("agent"))
                .cloned()
                .unwrap_or_else(|| p.clone());
            let mut draft: AcpAgentConfig = serde_json::from_value(raw)?;
            let settings = hub.settings.read().unwrap().clone();
            crate::acp_agents::resolve_for_test(&mut draft, &settings)?;
            let (res, commands) =
                crate::agents::custom_acp::probe::test_acp_agent_with_commands(&draft).await;
            if res.ok && !draft.id.trim().is_empty() {
                if let Some(saved) = crate::acp_agents::find(&settings, draft.id.trim()) {
                    if saved.command == draft.command && saved.args == draft.args {
                        if !res.models.is_empty() {
                            hub.apply_refreshed_models_with_scope(
                                ToolKind::Acp,
                                Some(&saved.id),
                                &res.models,
                                None,
                            );
                        }
                        if !commands.is_empty() {
                            if let Ok(aid) = AgentId::custom_acp(&saved.id) {
                                hub.save_probed_tool_commands(&aid, &commands, None);
                            }
                        }
                    }
                }
            }
            serde_json::to_value(res)?
        }
        AGENTS_COMMANDS => {
            let raw = raw_agent_or_tool(&p);
            if matches!(raw, Some("shell" | "files" | "browser")) {
                return Ok(json!([]));
            }
            if raw == Some("acp")
                && p["acpAgentId"]
                    .as_str()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
            {
                return Ok(json!([]));
            }
            let agent_id = parse_agent_param(&p)?;
            let mode = match p.get("mode") {
                None | Some(Value::Null) => SessionMode::Structured,
                Some(v) => serde_json::from_value(v.clone()).map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "session.unknownMode",
                        "Unknown session mode",
                    )
                })?,
            };
            let raw_cwd = p["cwd"].as_str().unwrap_or("");
            let cwd = if raw_cwd.trim().is_empty() {
                crate::paths::home()
            } else {
                crate::paths::expand(raw_cwd)
            };
            let account_id = p["accountId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let permission_mode = p["permissionMode"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let cmds = hub
                .agent_commands_async(crate::hub::AgentCommandsQuery {
                    agent_id,
                    cwd,
                    account_id,
                    mode,
                    permission_mode,
                })
                .await?;
            serde_json::to_value(cmds)?
        }
        AGENTS_MODELS | TOOLS_MODELS => {
            let refresh = p["refresh"].as_bool() == Some(true);
            let agent_id = match parse_agent_param(&p) {
                Ok(id) => id,
                Err(e) => {
                    if !refresh
                        && p["tool"].as_str().map(str::trim) == Some("acp")
                        && p["acpAgentId"].as_str().map(str::trim).is_none_or(str::is_empty)
                    {
                        return Ok(json!([]));
                    }
                    return Err(e);
                }
            };
            let account = hub.agent_model_scope(
                &agent_id,
                p["accountId"].as_str().filter(|s| !s.is_empty()),
            );
            let cached = hub.saved_or_fallback_for(&agent_id, account.as_deref());
            if refresh {
                let models = hub.refresh_agent_models(&agent_id, account).await?;
                let added = models.iter().filter(|m| !cached.iter().any(|c| c.id == m.id)).count();
                json!({ "models": models, "added": added, "changed": models != cached })
            } else if hub.needs_models_probe_for(&agent_id, account.as_deref()) {
                if let Some(models) = hub
                    .probe_agent_models_once(&agent_id, account.clone(), !cached.is_empty())
                    .await
                {
                    serde_json::to_value(models)?
                } else {
                    let settings = hub.settings.read().unwrap().clone();
                    let models = match hub.agents.resolve(&agent_id, &settings) {
                        Some(agent) => match agent.probe() {
                            Some(probe) => probe
                                .probe_models(hub, &settings, account.as_deref())
                                .await
                                .map(|r| r.models)
                                .unwrap_or_default(),
                            None => vec![],
                        },
                        None => vec![],
                    };
                    hub.remember_agent_models(&agent_id, account.as_deref(), &models);
                    serde_json::to_value(if models.is_empty() {
                        cached
                    } else {
                        hub.saved_or_fallback_for(&agent_id, account.as_deref())
                    })?
                }
            } else {
                serde_json::to_value(cached)?
            }
        }
        AGENTS_MODEL_CONFIG | TOOLS_MODEL_CONFIG => {
            let model = s(&p, "model")?;
            if model.is_empty() {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing parameter: model",
                )
                .param("param", "model")
                .into());
            }
            let agent_id = if raw_agent_or_tool(&p).is_some() {
                parse_agent_param(&p)?
            } else {
                // Legacy v1 `tools.modelConfig` callers omit `tool` because only Cursor supported it.
                AgentId::builtin(ToolKind::Cursor.as_str())
            };
            let account_id = p["accountId"].as_str().filter(|s| !s.is_empty());
            serde_json::to_value(
                hub.model_config_for(&agent_id, model, p["cwd"].as_str().unwrap_or(""), account_id)
                    .await?,
            )?
        }
        AGENTS_LATEST | TOOLS_LATEST => {
            let hub2 = hub.clone();
            let refresh = p["refresh"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::toolupdate::latest(&hub2, refresh)).await?
        }
        AGENTS_UPDATE | TOOLS_UPDATE => {
            let agent_id = parse_agent_param(&p)?;
            crate::toolupdate::start_agent(hub, agent_id).await?
        }
        AGENTS_QUOTA | TOOLS_QUOTA => {
            if let Some(raw) = raw_agent_or_tool(&p) {
                match raw {
                    "shell" => {
                        return Err(AppError::unsupported(
                            "quota.shellUnsupported",
                            "Terminal sessions do not have models or quota",
                        )
                        .into())
                    }
                    "files" => {
                        return Err(AppError::unsupported(
                            "quota.filesUnsupported",
                            "Files sessions do not have models or quota",
                        )
                        .into())
                    }
                    "browser" => {
                        return Err(AppError::unsupported(
                            "quota.browserUnsupported",
                            "Browser sessions do not have models or quota",
                        )
                        .into())
                    }
                    _ => {}
                }
            }
            let agent_id = parse_agent_param(&p)?;
            let account_id = p["accountId"].as_str().filter(|s| !s.is_empty());
            let settings = hub.settings.read().unwrap().clone();
            let refresh = p["refresh"].as_bool().unwrap_or(false);
            let agent = hub.agents.resolve(&agent_id, &settings).ok_or_else(|| {
                AppError::unsupported(
                    "quota.toolUnsupported",
                    format!("{} does not have a unified account quota", agent_id.as_str()),
                )
            })?;
            crate::probe::quota_for_agent(hub, agent, &settings, account_id, refresh).await?
        }
        AGENTS_QUOTAS | TOOLS_QUOTAS => {
            let agent_filter = parse_optional_agent_param(&p)?;
            let refresh = p["refresh"].as_bool().unwrap_or(false);
            let refresh_inactive = p["refreshInactive"].as_bool().unwrap_or(false);
            crate::probe::quotas_for_registry(hub, agent_filter.as_ref(), refresh, refresh_inactive)
                .await?
        }
        AGENTS_ACCOUNTS_LIST | TOOLS_ACCOUNTS_LIST => {
            let agent_filter = parse_optional_agent_param(&p)?;
            let check_native = p["checkNative"].as_bool().unwrap_or(true);
            let hub2 = hub.clone();
            let filter_clone = agent_filter.clone();
            let list = tokio::task::spawn_blocking(move || {
                let in_use = hub2.account_in_use_counts();
                let base_dir = hub2.accounts.base_dir().to_path_buf();
                hub2.accounts.list(
                    filter_clone.as_ref(),
                    &in_use,
                    &|agent, aid| crate::probe::cached_quota(agent, aid, &base_dir),
                    check_native,
                )
            })
            .await?;
            let active_logins: Vec<_> = hub
                .logins
                .active_jobs(agent_filter.as_ref())
                .into_iter()
                .filter(|j| {
                    j.agent
                        .as_ref()
                        .is_some_and(|a| hub.accounts.supports_accounts(a))
                })
                .collect();
            json!({ "agents": list, "tools": list, "logins": active_logins })
        }
        AGENTS_ACCOUNTS_CAPTURE | TOOLS_ACCOUNTS_CAPTURE => {
            let agent_id = parse_agent_param(&p)?;
            let label = p["label"].as_str().map(str::to_string);
            let source = p["source"].as_str().map(str::to_string);
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let mut v = hub2.accounts.capture_with_source(
                    &agent_id,
                    label.as_deref(),
                    source.as_deref(),
                )?;
                if let Some(driver) = hub2.accounts.driver(&agent_id) {
                    driver.post_capture(&hub2.accounts, &mut v, label.as_deref());
                }
                hub2.publish_accounts_updated(&agent_id, v.active.then(|| v.id.clone()));
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_SAVE | TOOLS_ACCOUNTS_SAVE => {
            let agent_id = parse_agent_param(&p)?;
            let auth_kind = p
                .get("authKind")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<AccountAuthKind>(v.clone()))
                .transpose()?;
            let api_config = p
                .get("apiConfig")
                .filter(|v| !v.is_null())
                .map(|v| serde_json::from_value::<ApiKeyConfig>(v.clone()))
                .transpose()?;
            let req = crate::accounts::SaveAccountRequest {
                agent: agent_id.clone(),
                id: p["id"].as_str().map(str::to_string),
                label: p["label"].as_str().map(str::to_string),
                auth_kind,
                allow_auto_failover: p["allowAutoFailover"].as_bool(),
                priority: p["priority"].as_i64().map(|n| n as i32),
                api_config,
                verified_identity: None,
                activate: p["activate"].as_bool().unwrap_or(false),
            };
            let clear_cache = req.api_config.is_some();
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let mut req = req;
                let verified_payload = if let Some(driver) = hub2.accounts.driver(&agent_id) {
                    driver.verify_before_save(&mut req)?
                } else {
                    None
                };
                let v = hub2.accounts.save(req)?;
                if clear_cache {
                    crate::probe::clear_account_cache(&agent_id, &v.id);
                }
                if let Some(driver) = hub2.accounts.driver(&agent_id) {
                    driver.post_save(&hub2.accounts, &v, verified_payload);
                }
                hub2.on_account_updated(&agent_id, &v);
                hub2.publish_accounts_updated(&agent_id, v.active.then(|| v.id.clone()));
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_CONVERT | TOOLS_ACCOUNTS_CONVERT => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let to = serde_json::from_value::<AccountAuthKind>(p["to"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "account.invalidConvertTarget", "Parameter 'to' must be apiKey or oauth")
            })?;
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let v = match hub2.accounts.driver(&agent_id) {
                    Some(driver) => driver.convert_auth(&hub2.accounts, &account_id, to)?,
                    None => {
                        return Err(AppError::unsupported(
                            "account.convertCodexOnly",
                            "Only Codex accounts can be converted",
                        )
                        .into())
                    }
                };
                crate::probe::clear_account_cache(&agent_id, &v.id);
                hub2.on_account_updated(&agent_id, &v);
                hub2.publish_accounts_updated(&agent_id, v.active.then(|| v.id.clone()));
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_DELETE | TOOLS_ACCOUNTS_DELETE => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                hub2.accounts.delete(&agent_id, &account_id)?;
                crate::probe::clear_account_cache(&agent_id, &account_id);
                hub2.on_account_deleted(&agent_id, &account_id);
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            Value::Null
        }
        AGENTS_ACCOUNTS_ACTIVATE | TOOLS_ACCOUNTS_ACTIVATE => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let out = hub2.accounts.activate(&agent_id, &account_id)?;
                if out.host_switched {
                    hub2.on_host_account_activated(&agent_id, &account_id, Some("host_active"));
                } else {
                    hub2.publish_accounts_updated(&agent_id, Some(account_id));
                }
                Ok::<_, anyhow::Error>(out)
            })
            .await??;
            json!({ "account": outcome.account, "hostSwitched": outcome.host_switched })
        }
        AGENTS_ACCOUNTS_REORDER | TOOLS_ACCOUNTS_REORDER => {
            let agent_id = parse_agent_param(&p)?;
            let ids: Vec<String> = serde_json::from_value(p["ids"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: ids").param("param", "ids")
            })?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                hub2.accounts.reorder(&agent_id, &ids)?;
                hub2.publish_accounts_updated(&agent_id, None);
                Ok(())
            })
            .await??;
            Value::Null
        }
        AGENTS_ACCOUNTS_TEST | TOOLS_ACCOUNTS_TEST => {
            let agent_id = parse_agent_param(&p)?;
            let mut cfg: ApiKeyConfig = serde_json::from_value(p["apiConfig"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: apiConfig").param("param", "apiConfig")
            })?;
            let saved = p["accountId"]
                .as_str()
                .and_then(|id| hub.accounts.get_stored(&agent_id, id))
                .and_then(|a| a.api_config);
            resolve_account_test_config(&mut cfg, saved.as_ref())?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                let settings = hub2.settings.read().unwrap().clone();
                let res = hub2
                    .agents
                    .resolve(&agent_id, &settings)
                    .and_then(|a| a.probe().and_then(|p| p.test_api_key(&cfg)))
                    .unwrap_or_else(|| {
                        Err(AppError::unsupported(
                            "account.testConnectionUnsupported",
                            format!("Connection testing is not supported for {}", agent_id.as_str()),
                        )
                        .param("tool", agent_id.as_str())
                        .param("agent", agent_id.as_str())
                        .into())
                    });
                match res {
                    Ok(models) => json!({ "ok": true, "models": models }),
                    Err(e) => {
                        let detail = e.chain().find_map(|c| c.downcast_ref::<AppError>()).and_then(|a| a.detail.clone());
                        let mut v = json!({ "ok": false, "error": e.to_string() });
                        if let Some(d) = detail {
                            v["errorDetail"] = json!(d);
                        }
                        v
                    }
                }
            })
            .await?
        }
        AGENTS_ACCOUNTS_SET_POLICY | TOOLS_ACCOUNTS_SET_POLICY => {
            let agent_id = parse_agent_param(&p)?;
            let auto_failover = p["autoFailover"].as_bool().ok_or_else(|| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: autoFailover")
                    .param("param", "autoFailover")
            })?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                hub2.accounts.set_policy(&agent_id, auto_failover)?;
                hub2.publish_accounts_updated(&agent_id, None);
                Ok(())
            })
            .await??;
            Value::Null
        }
        AGENTS_ACCOUNTS_LOGIN_START | TOOLS_ACCOUNTS_LOGIN_START => {
            let agent_id = parse_agent_param(&p)?;
            let req = crate::account_login::StartLoginRequest {
                agent: agent_id,
                mode: p["mode"].as_str().map(str::to_string),
                account_id: p["accountId"].as_str().map(str::to_string),
                label: p["label"].as_str().map(str::to_string),
            };
            let settings = hub.settings.read().unwrap().clone();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let changed_hub = hub.clone();
            let on_changed: crate::account_login::AccountsChangedFn = Arc::new(move |a, aid, host_switched| {
                if host_switched {
                    if let Some(id) = aid {
                        changed_hub.on_host_account_activated(a, &id, Some("host_active"));
                        return;
                    }
                }
                changed_hub.publish_accounts_updated(a, aid);
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.start(req, &settings, emit, on_changed)).await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_LOGIN_INPUT | TOOLS_ACCOUNTS_LOGIN_INPUT => {
            let job_id = s(&p, "jobId")?.to_string();
            let input = p["input"].as_str().unwrap_or("").to_string();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.send_input(&job_id, &input, emit)).await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_LOGIN_CANCEL | TOOLS_ACCOUNTS_LOGIN_CANCEL => {
            let job_id = s(&p, "jobId")?.to_string();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.cancel(&job_id, emit)).await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_EXPORT | TOOLS_ACCOUNTS_EXPORT => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.accounts.export_bundle(&agent_id, &account_id)).await??
        }
        AGENTS_ACCOUNTS_REVEAL | TOOLS_ACCOUNTS_REVEAL => {
            let agent_id = parse_agent_param(&p)?;
            let account_id = s(&p, "accountId")?.to_string();
            let hub2 = hub.clone();
            let cfg = tokio::task::spawn_blocking(move || hub2.accounts.reveal_api_config(&agent_id, &account_id)).await??;
            serde_json::to_value(cfg)?
        }
        AGENTS_ACCOUNTS_IMPORT | TOOLS_ACCOUNTS_IMPORT => {
            let bundle = if p.get("bundle").is_some() { p["bundle"].clone() } else { p.clone() };
            let hub2 = hub.clone();
            let view = tokio::task::spawn_blocking(move || {
                let v = hub2.accounts.import_bundle(bundle)?;
                if let Some(a) = v.agent.as_ref() {
                    hub2.publish_accounts_updated(a, v.active.then(|| v.id.clone()));
                }
                Ok::<_, anyhow::Error>(v)
            })
            .await??;
            serde_json::to_value(view)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_LIST | TOOLS_ACCOUNTS_PROVIDERS_LIST => {
            let agent_id = parse_agent_param(&p)?;
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let logins = hub.logins.active_jobs(Some(&agent_id));
            let summary = tokio::task::spawn_blocking(move || {
                agent.provider_auth().unwrap().list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_SAVE_KEY | TOOLS_ACCOUNTS_PROVIDERS_SAVE_KEY => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let api_key = s(&p, "apiKey")?.to_string();
            let label = p["label"].as_str().map(str::to_string);
            let active = p["active"].as_bool().unwrap_or(true);
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let summary = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                pa.save_key(&settings, &provider_id, &api_key, label.as_deref(), active)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                pa.list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_SWITCH | TOOLS_ACCOUNTS_PROVIDERS_SWITCH => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let credential_id = s(&p, "credentialId")?.to_string();
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let summary = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                pa.switch_credential(&settings, &provider_id, &credential_id)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                pa.list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_REMOVE | TOOLS_ACCOUNTS_PROVIDERS_REMOVE => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let credential_id = s(&p, "credentialId")?.to_string();
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let summary = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                pa.remove_credential(&settings, &provider_id, &credential_id)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                pa.list(logins)
            })
            .await??;
            serde_json::to_value(summary)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_EXPORT | TOOLS_ACCOUNTS_PROVIDERS_EXPORT => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = p["providerId"].as_str().map(str::to_string);
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let bundle = tokio::task::spawn_blocking(move || {
                agent.provider_auth().unwrap().export_credentials(&settings, provider_id.as_deref())
            })
            .await??;
            json!({ "bundle": bundle })
        }
        AGENTS_ACCOUNTS_PROVIDERS_IMPORT | TOOLS_ACCOUNTS_PROVIDERS_IMPORT => {
            let agent_id = parse_agent_param(&p)?;
            let bundle = s(&p, "bundle")?.to_string();
            let settings = hub.settings.read().unwrap().clone();
            let agent = hub
                .agents
                .resolve(&agent_id, &settings)
                .filter(|a| a.provider_auth().is_some())
                .ok_or_else(|| crate::provider_auth::err_provider_auth_unsupported(agent_id.as_str()))?;
            let hub2 = hub.clone();
            let (imported, summary) = tokio::task::spawn_blocking(move || {
                let pa = agent.provider_auth().unwrap();
                let n = pa.import_credentials(&settings, &bundle)?;
                hub2.publish_accounts_updated(&agent_id, None);
                let logins = hub2.logins.active_jobs(Some(&agent_id));
                let s = pa.list(logins)?;
                Ok::<_, anyhow::Error>((n, s))
            })
            .await??;
            json!({ "imported": imported, "summary": summary })
        }
        AGENTS_ACCOUNTS_PROVIDERS_LOGIN_START | TOOLS_ACCOUNTS_PROVIDERS_LOGIN_START => {
            let agent_id = parse_agent_param(&p)?;
            let provider_id = s(&p, "providerId")?.to_string();
            let method = s(&p, "method")?.to_string();
            let answers: std::collections::BTreeMap<String, String> = match p.get("answers") {
                Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "account.invalidProviderParam",
                        "Invalid answers",
                    )
                    .param("field", "answers")
                })?,
                _ => std::collections::BTreeMap::new(),
            };
            let settings = hub.settings.read().unwrap().clone();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let changed_hub = hub.clone();
            let on_changed: crate::account_login::AccountsChangedFn = Arc::new(move |a, aid, _| {
                changed_hub.publish_accounts_updated(a, aid);
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || {
                hub2.logins.start_provider_login(
                    &agent_id,
                    &provider_id,
                    &method,
                    answers,
                    &settings,
                    emit,
                    on_changed,
                )
            })
            .await??;
            serde_json::to_value(upd)?
        }
        AGENTS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL | TOOLS_ACCOUNTS_PROVIDERS_LOGIN_CANCEL => {
            let job_id = s(&p, "jobId")?.to_string();
            let emit_hub = hub.clone();
            let emit: crate::account_login::LoginEmitFn = Arc::new(move |upd| {
                emit_hub.publish(None, methods::EV_AGENTS_ACCOUNT_LOGIN, serde_json::to_value(&upd).unwrap_or(Value::Null));
            });
            let hub2 = hub.clone();
            let upd = tokio::task::spawn_blocking(move || hub2.logins.cancel(&job_id, emit)).await??;
            serde_json::to_value(upd)?
        }
        _ => return Err(AppError::method_not_found(method).into()),
    })
}
