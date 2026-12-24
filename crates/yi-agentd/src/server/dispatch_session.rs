//! RPC dispatch for session lifecycle, schedules, PTY, search, sidebar order, and connection-only guards.

use super::{read_sessions, s, subscribe_backlog};
use crate::adapters::AdapterCmd;
use crate::hub::{CreateParams, Hub};
use anyhow::Result;
use base64::Engine;
use yi_proto::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

pub(super) async fn dispatch(
    hub: &Arc<Hub>,
    subs: Option<&Mutex<HashSet<String>>>,
    local: bool,
    from_client_rpc: bool,
    method: &str,
    p: Value,
) -> Result<Value> {
    use methods::*;
    Ok(match method {
        SESSION_COMPUTER_USE => {
            hub.computer_use(s(&p, "sessionId")?, s(&p, "action")?).await?
        }
        SESSION_BROWSER_USE => hub.browser_use(s(&p, "sessionId")?, s(&p, "action")?, &p).await?,
        SESSION_LIST => {
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || hub2.list()).await?;
            serde_json::to_value(list)?
        }
        SESSION_CREATE => {
            let mut params: CreateParams = serde_json::from_value(p)?;
            let create_target = params
                .agent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(params.tool.trim());
            if !local && ToolKind::parse(create_target) == Some(ToolKind::Browser) {
                if params.browser_engine == Some(BrowserEngine::Native) {
                    return Err(AppError::unsupported(
                        "browser.remoteNativeUnsupported",
                        "Remote hosts only support Host Chrome (CDP) browser mode",
                    )
                    .into());
                }
                params.browser_engine = Some(BrowserEngine::Cdp);
            }
            let clone_src = params
                .browser_clone_from
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let lock_agent_key = SessionKind::parse(create_target, params.acp_agent_id.as_deref())
                .ok()
                .and_then(|kind| match kind {
                    SessionKind::Agent(aid) => Some(aid.as_str().to_string()),
                    _ => None,
                });
            let _import_guard = if let (Some(rid), Some(agent_key)) = (
                params
                    .resume_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                lock_agent_key,
            ) {
                if !params.side_chat
                    && params.parent_id.is_none()
                    && params.handoff_from.is_none()
                {
                    Some(hub.lock_external_import(&agent_key, rid).await)
                } else {
                    None
                }
            } else {
                None
            };
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.create(params)).await??;
            if let (Some(src), Some(dst)) = (clone_src.as_deref(), info.browser.as_ref().map(|b| b.profile_id.as_str())) {
                hub.browsers.snapshot_live_cookies_to_clone(src, dst).await;
            }
            serde_json::to_value(info)?
        }
        SESSION_SUBSCRIBE => {
            let sid = s(&p, "sessionId")?.to_string();
            // Register the subscription before fetching the backlog; events in between may be duplicated, and clients dedupe by seq
            if let Some(subs) = subs {
                subs.lock().unwrap().insert(sid);
            }
            subscribe_backlog(hub, &p).await?
        }
        SESSION_STATUS_LINE => {
            let sid = s(&p, "sessionId")?;
            crate::statusline::query(hub, sid, p["git"].as_bool().unwrap_or(true)).await?
        }
        SESSION_HISTORY => {
            let sid = s(&p, "sessionId")?.to_string();
            let before = p["beforeSeq"].as_i64();
            let since = p["sinceSeq"].as_i64().filter(|&v| v > 0 && before.is_none());
            let limit = p["limit"].as_u64().unwrap_or(500) as usize;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                if let Some(since_seq) = since {
                    let (events, more) = hub2.backlog_since_bounded(&sid, since_seq, limit)?;
                    Ok(json!({ "events": events, "sinceSeq": since_seq, "hasMore": more }))
                } else {
                    let (events, more) = hub2.backlog_tail(&sid, before, limit)?;
                    Ok(json!({ "events": events, "hasMore": more }))
                }
            })
            .await??
        }
        SESSION_USER_MESSAGES => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                let items = hub2.user_messages(&sid)?;
                Ok(json!({ "items": items }))
            })
            .await??
        }
        SESSION_UNSUBSCRIBE => {
            let sid = s(&p, "sessionId")?;
            if let Some(subs) = subs {
                subs.lock().unwrap().remove(sid);
            }
            Value::Null
        }
        SESSION_SEND => {
            let sid = s(&p, "sessionId")?.to_string();
            let text = p["text"].as_str().unwrap_or("").to_string();
            let images: Vec<crate::hub::IncomingImage> =
                serde_json::from_value(p["images"].clone()).unwrap_or_default();
            if text.trim().is_empty() && images.is_empty() {
                return Err(AppError::coded(error_codes::INVALID_PARAMS, "session.messageEmpty", "Message cannot be empty").into());
            }
            let queue = p["queue"].as_bool().unwrap_or(false);
            let delivery: yi_proto::SendDelivery = p
                .get("delivery")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(yi_proto::SendDelivery::Auto);
            let origin = p["origin"].as_str().filter(|o| !o.is_empty()).map(|o| o.chars().take(32).collect::<String>());
            if from_client_rpc && origin.as_deref() == Some(crate::scheduler::SCHEDULE_ORIGIN) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "schedule.reservedOrigin",
                    "Reserved origin `schedule` cannot be set via session.send",
                )
                .into());
            }
            let human_takeover = from_client_rpc && origin.is_none();
            let reads = read_sessions(&p);
            if hub.info(&sid).is_ok_and(|i| i.computer_use) {
                hub.desktop
                    .refresh_window_cache_if_stale(std::time::Duration::from_secs(2))
                    .await;
            }
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                hub2.send_with_delivery(&sid, &text, images, queue, delivery, origin, reads, human_takeover)
            })
            .await??;
            Value::Null
        }
        SESSION_QUEUE => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            // resume / sendNow may start the tool process, like session.send
            tokio::task::spawn_blocking(move || hub2.queue_action(&sid, &p)).await??
        }
        SESSION_INTERRUPTED => {
            let sid = s(&p, "sessionId")?.to_string();
            let action = s(&p, "action")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.interrupted_action(&sid, &action)).await??;
            Value::Null
        }
        SESSION_SET_PERMISSION_MODE => {
            let sid = s(&p, "sessionId")?.to_string();
            let mode = s(&p, "mode")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_permission_mode(&sid, &mode)).await??;
            Value::Null
        }
        SESSION_COMMANDS => {
            let sid = s(&p, "sessionId")?.to_string();
            let cmds = hub.session_commands_async(&sid).await?;
            serde_json::to_value(cmds)?
        }
        SESSION_SET_MODE => {
            let mode: SessionMode = serde_json::from_value(p["mode"].clone())
                .map_err(|_| AppError::coded(error_codes::INVALID_PARAMS, "session.unknownMode", "Unknown session mode"))?;
            hub.set_mode(s(&p, "sessionId")?, mode).await?;
            Value::Null
        }
        SESSION_AUTO_RESUME => {
            let sid = s(&p, "sessionId")?.to_string();
            let action = s(&p, "action")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.auto_resume_action(&sid, &action)).await??;
            Value::Null
        }
        SESSION_SCHEDULES_LIST => {
            let sid = p["sessionId"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || {
                hub2.schedules.list(&hub2, sid.as_deref())
            })
            .await??;
            serde_json::to_value(list)?
        }
        SESSION_SCHEDULES_CREATE => {
            let sid = s(&p, "sessionId")?.to_string();
            let prompt = s(&p, "prompt")?.to_string();
            let overlap = crate::scheduler::parse_overlap_policy(p["overlapPolicy"].as_str())?;
            let max_runs = match p.get("maxRuns") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.invalidMaxRuns",
                                "`maxRuns` must be a positive integer",
                            )
                        })?,
                ),
            };
            let input = crate::scheduler::CreateScheduleInput {
                session_id: sid,
                name: p["name"].as_str().map(str::to_string),
                prompt,
                cron: p["cron"].as_str().map(str::to_string),
                delay_seconds: p["delaySeconds"].as_i64(),
                run_at: p.get("runAt").filter(|v| !v.is_null()).cloned(),
                overlap_policy: overlap,
                max_runs,
                expires_at: p.get("expiresAt").filter(|v| !v.is_null()).cloned(),
                enabled: p["enabled"].as_bool(),
                created_by: "user".into(),
            };
            let hub2 = hub.clone();
            let out = tokio::task::spawn_blocking(move || hub2.schedules.create(&hub2, input))
                .await??;
            json!({
                "schedule": out.schedule,
                "warnings": out.warnings,
                "hostTimezone": out.host_timezone,
            })
        }
        SESSION_SCHEDULES_UPDATE => {
            let id = s(&p, "id")?.to_string();
            let overlap = crate::scheduler::parse_overlap_policy(p["overlapPolicy"].as_str())?;
            let max_runs = match p.get("maxRuns") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => Some(Some(
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "schedule.invalidMaxRuns",
                                "`maxRuns` must be a positive integer or null",
                            )
                        })?,
                )),
            };
            let expires_at = match p.get("expiresAt") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => Some(Some(v.clone())),
            };
            let input = crate::scheduler::UpdateScheduleInput {
                id,
                name: p["name"].as_str().map(str::to_string),
                prompt: p["prompt"].as_str().map(str::to_string),
                cron: p["cron"].as_str().map(str::to_string),
                delay_seconds: p["delaySeconds"].as_i64(),
                run_at: p.get("runAt").filter(|v| !v.is_null()).cloned(),
                overlap_policy: overlap,
                enabled: p["enabled"].as_bool(),
                max_runs,
                expires_at,
            };
            let hub2 = hub.clone();
            let sched = tokio::task::spawn_blocking(move || hub2.schedules.update(&hub2, input))
                .await??;
            serde_json::to_value(sched)?
        }
        SESSION_SCHEDULES_DELETE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            let deleted = tokio::task::spawn_blocking(move || hub2.schedules.delete(&hub2, &id))
                .await??;
            serde_json::to_value(deleted)?
        }
        SESSION_SCHEDULES_RUN_NOW => {
            let id = s(&p, "id")?.to_string();
            let run = hub.schedules.run_now(&hub, &id).await?;
            serde_json::to_value(run)?
        }
        SESSION_SCHEDULES_RUNS => {
            let id = s(&p, "id")
                .or_else(|_| s(&p, "scheduleId"))?
                .to_string();
            let limit = p["limit"].as_u64().unwrap_or(20).clamp(1, 200) as usize;
            let hub2 = hub.clone();
            let runs = tokio::task::spawn_blocking(move || hub2.schedules.runs(&hub2, &id, limit))
                .await??;
            serde_json::to_value(runs)?
        }
        SESSION_SCHEDULES_PREVIEW => {
            let input = crate::scheduler::PreviewScheduleInput {
                cron: p["cron"].as_str().map(str::to_string),
                delay_seconds: p["delaySeconds"].as_i64(),
                run_at: p.get("runAt").filter(|v| !v.is_null()).cloned(),
                count: p["count"].as_u64().map(|n| n as usize),
            };
            let hub2 = hub.clone();
            let preview = tokio::task::spawn_blocking(move || hub2.schedules.preview(input))
                .await??;
            serde_json::to_value(preview)?
        }
        SESSION_PIN => {
            let sid = s(&p, "sessionId")?.to_string();
            let pinned = p["pinned"].as_bool().unwrap_or(true);
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.pin(&sid, pinned)).await??;
            Value::Null
        }
        SIDEBAR_ORDER_GET => {
            let hub2 = hub.clone();
            let order = tokio::task::spawn_blocking(move || hub2.get_sidebar_order()).await??;
            serde_json::to_value(order)?
        }
        SIDEBAR_ORDER_SET => {
            let params: SidebarOrderSetParams = serde_json::from_value(p)?;
            let hub2 = hub.clone();
            let order = tokio::task::spawn_blocking(move || hub2.set_sidebar_order(params)).await??;
            serde_json::to_value(order)?
        }
        SEARCH_MESSAGES => {
            let q = s(&p, "query")?.trim().to_string();
            if q.is_empty() {
                return Ok(json!([]));
            }
            let limit = p["limit"].as_u64().unwrap_or(50).min(200) as usize;
            let role = match p["role"].as_str().unwrap_or("all") {
                "user" => SearchMessageRole::User,
                "assistant" => SearchMessageRole::Assistant,
                _ => SearchMessageRole::All,
            };
            let permit = hub
                .search_gate
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| anyhow::anyhow!("search gate closed"))?;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                hub2.search_with_role(&q, role, limit)
            })
            .await??
        }
        SEARCH_SESSIONS => {
            let q = s(&p, "query")?.trim().to_string();
            if q.is_empty() {
                return Ok(json!([]));
            }
            let limit = p["limit"].as_u64().unwrap_or(50).min(100) as usize;
            let scope = match p["scope"].as_str().unwrap_or("host") {
                "all" => SearchSessionScope::All,
                _ => SearchSessionScope::Host,
            };
            let permit = hub
                .search_gate
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| anyhow::anyhow!("search gate closed"))?;
            let hub2 = hub.clone();
            let hits = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                hub2.search_sessions(&q, scope, limit)
            })
            .await??;
            serde_json::to_value(hits)?
        }
        SESSION_ENTER_WORKTREE => {
            let sid = s(&p, "sessionId")?.to_string();
            let name = p["name"].as_str().map(str::to_string);
            let branch = p["branch"].as_str().map(str::to_string);
            let base = p["base"].as_str().map(str::to_string);
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || {
                hub2.enter_worktree(&sid, name.as_deref(), branch.as_deref(), base.as_deref())
            })
            .await??;
            serde_json::to_value(info)?
        }
        SESSION_RENAME_WORKTREE => {
            let sid = s(&p, "sessionId")?.to_string();
            let branch = s(&p, "branch")?.to_string();
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.rename_worktree_branch(&sid, &branch)).await??;
            serde_json::to_value(info)?
        }
        SESSION_SET_CLIENT_MCP => {
            let sid = s(&p, "sessionId")?.to_string();
            let list: Vec<ClientMcp> = serde_json::from_value(p["clientMcp"].clone()).map_err(|e| {
                AppError::coded(error_codes::INVALID_PARAMS, "clientMcp.invalid", format!("Invalid clientMcp: {e}"))
                    .param("cause", e.to_string())
            })?;
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.set_client_mcp(&sid, list)).await??;
            serde_json::to_value(info)?
        }
        SESSION_SET_SYSTEM_PROMPT => {
            let sid = s(&p, "sessionId")?.to_string();
            let prompt = p["prompt"].as_str().map(str::to_string);
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.set_system_prompt(&sid, prompt)).await??;
            serde_json::to_value(info)?
        }
        SESSION_SET_BOT => {
            let sid = s(&p, "sessionId")?.to_string();
            let bot: Option<BotLink> = serde_json::from_value(p["bot"].clone()).map_err(|e| {
                AppError::coded(error_codes::INVALID_PARAMS, "bots.invalidLink", format!("Invalid bot link: {e}"))
                    .param("cause", e.to_string())
            })?;
            let hub2 = hub.clone();
            let info = tokio::task::spawn_blocking(move || hub2.set_bot(&sid, bot)).await??;
            serde_json::to_value(info)?
        }
        BOT_MCP => {
            return Err(AppError::forbidden("server.mcpProxyLocalOnly", "MCP proxy accepts local connections only").into());
        }
        // Handled in serve_conn, which knows the connection
        CLIENT_HELLO | CLIENT_MCP_RESULT | CLIENT_MCP_PROXY | CLIENTS_LIST | CLIENT_CALL | CLIENT_RESULT | CLIENT_EVENT => {
            return Err(AppError::forbidden("server.clientConnOnly", "Can only be called on a client connection").into());
        }
        SESSION_IMAGE => {
            let (sid, iid) = (s(&p, "sessionId")?.to_string(), s(&p, "imageId")?.to_string());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.image(&sid, &iid)).await??
        }
        SESSION_ATTACH_FILE => {
            let sid = s(&p, "sessionId")?.to_string();
            let (name, data) = (s(&p, "name")?.to_string(), s(&p, "data")?.to_string());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                hub2.info(&sid)?;
                crate::hub::attach_file(&sid, &name, &data)
            })
            .await??
        }
        SESSION_ATTACH_APPEND => {
            let sid = s(&p, "sessionId")?.to_string();
            let (path, data) = (s(&p, "path")?.to_string(), s(&p, "data")?.to_string());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || -> Result<Value> {
                hub2.info(&sid)?;
                crate::hub::attach_append(&sid, &path, &data)
            })
            .await??
        }
        SESSION_LOG_FILE => {
            let sid = s(&p, "sessionId")?.to_string();
            // Terminal mode: make sure the recorded tool session is still the one this process is on
            hub.guess_terminal_session(&sid).await;
            let info = hub.info(&sid)?;
            let terminal = info.mode == SessionMode::Terminal;
            // Whether there is anything to hand off, so the client doesn't have to fetch events to find out.
            // Messages typed into a terminal aren't in our event log, so terminal mode asks the tool's own log
            let logged = if terminal { 0 } else { hub.store.count_user_messages(&info.id)? };
            let (path, has_user) = match info.external_id.clone() {
                Some(ext) => {
                    let hub2 = hub.clone();
                    let info2 = info.clone();
                    tokio::task::spawn_blocking(move || {
                        let settings = hub2.settings.read().unwrap().clone();
                        let agent = hub2.agents.resolve_session(&info2, &settings);
                        let hist = agent.as_ref().and_then(|a| a.history());
                        let path = hist.and_then(|h| h.session_file(&ext, None));
                        let has = if terminal {
                            match hist {
                                Some(h) => h.has_user_messages(&ext, path.as_deref()),
                                None => logged > 0,
                            }
                        } else {
                            logged > 0
                        };
                        (path, has)
                    })
                    .await?
                }
                None => (None, logged > 0),
            };
            json!({ "path": path.map(|p| p.display().to_string()), "hasUser": has_user })
        }
        SESSION_REVOKE_READ => {
            crate::session_mcp::revoke(&hub, s(&p, "sessionId")?, s(&p, "targetId")?)?;
            Value::Null
        }
        SESSION_READ_GRANTS => crate::session_mcp::list_grants(&hub, s(&p, "sessionId")?)?,
        SESSION_DIGEST => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.guess_terminal_session(&sid).await;
            let h = hub.clone();
            let text = tokio::task::spawn_blocking(move || crate::session_mcp::reference_digest(&h, &sid)).await??;
            json!({ "text": text })
        }
        SESSION_MODELS => {
            let sid = s(&p, "sessionId")?.to_string();
            if p["refresh"].as_bool() == Some(true) {
                hub.refresh_session_models(&sid).await?
            } else {
                let hub2 = hub.clone();
                tokio::task::spawn_blocking(move || hub2.session_models(&sid)).await??
            }
        }
        SESSION_SET_MODEL => {
            let sid = s(&p, "sessionId")?.to_string();
            let model = p["model"].as_str().unwrap_or("").to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_model(&sid, &model)).await??;
            Value::Null
        }
        SESSION_CLEAR => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.clear(&sid).await?;
            if let Ok(bots) = hub.bots() {
                bots.reset_session_sync(&sid);
            }
            Value::Null
        }
        SESSION_REWIND => {
            let sid = s(&p, "sessionId")?.to_string();
            let target_user_seq = p["targetUserSeq"]
                .as_i64()
                .or_else(|| p["targetSeq"].as_i64())
                .ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: targetUserSeq")
                        .param("param", "targetUserSeq")
                })?;
            let restore_files = p["restoreFiles"].as_bool().unwrap_or(false);
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.rewind(&sid, target_user_seq, restore_files)).await??
        }
        SESSION_REWIND_UNDO => {
            let sid = s(&p, "sessionId")?.to_string();
            let undo_ref = s(&p, "undoRef")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.rewind_undo(&sid, &undo_ref)).await??
        }
        SESSION_COMPACT => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            let sid2 = sid.clone();
            tokio::task::spawn_blocking(move || hub2.compact(&sid2)).await??;
            if let Ok(bots) = hub.bots() {
                bots.reset_session_sync(&sid);
            }
            Value::Null
        }
        SESSION_STOP_TASK => {
            let sid = s(&p, "sessionId")?.to_string();
            let tid = s(&p, "taskId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.stop_task(&sid, &tid)).await??;
            Value::Null
        }
        SESSION_TASK_EVENTS => {
            let sid = s(&p, "sessionId")?.to_string();
            let tid = s(&p, "taskId")?.to_string();
            let limit = p["limit"].as_u64().map(|n| n as usize);
            let hub2 = hub.clone();
            let resp = tokio::task::spawn_blocking(move || hub2.task_events(&sid, &tid, limit)).await??;
            serde_json::to_value(resp)?
        }
        SESSION_SET_MODEL_CONFIG => {
            let sid = s(&p, "sessionId")?.to_string();
            let cid = s(&p, "configId")?.to_string();
            let val = s(&p, "value")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_model_config(&sid, &cid, &val)).await??;
            Value::Null
        }
        SESSION_SET_EFFORT => {
            let sid = s(&p, "sessionId")?.to_string();
            let effort = p["effort"].as_str().unwrap_or("").to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_effort(&sid, &effort)).await??;
            Value::Null
        }
        SESSION_SWITCH_ACCOUNT => {
            let sid = s(&p, "sessionId")?.to_string();
            let account_id = s(&p, "accountId")?.to_string();
            let auto_continue = p["autoContinue"].as_bool().unwrap_or(false);
            let info = hub.switch_session_account_async(&sid, &account_id, auto_continue).await?;
            serde_json::to_value(info)?
        }
        SESSION_RESUME => {
            let sid = s(&p, "sessionId")?.to_string();
            let cols = p["cols"].as_u64().unwrap_or(120) as u16;
            let rows = p["rows"].as_u64().unwrap_or(32) as u16;
            hub.guess_terminal_session(&sid).await;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.resume(&sid, cols, rows)).await??;
            Value::Null
        }
        SESSION_INTERRUPT => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.interrupt(&sid)).await??;
            Value::Null
        }
        SESSION_PERMISSION => {
            let sid = s(&p, "sessionId")?;
            let req_id = s(&p, "requestId")?;
            let opt_id = s(&p, "optionId")?;
            if !hub.desktop.try_resolve_confirm(hub, sid, req_id, opt_id) {
                hub.command(
                    sid,
                    AdapterCmd::Permission {
                        request_id: req_id.to_string(),
                        option_id: opt_id.to_string(),
                        answers: serde_json::from_value(p["answers"].clone()).unwrap_or_default(),
                    },
                )?;
            }
            Value::Null
        }
        SESSION_KILL => {
            let sid = s(&p, "sessionId")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.kill(&sid)).await??;
            Value::Null
        }
        SESSION_DELETE => {
            let sid = s(&p, "sessionId")?.to_string();
            let delete_profile = p["deleteProfile"].as_bool().unwrap_or(false);
            hub.prepare_session_delete(&sid, delete_profile).await;
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.delete_with_opts(&sid, delete_profile)).await??;
            Value::Null
        }
        SESSION_BATCH_DELETE => {
            let raw_ids = p
                .get("sessionIds")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: sessionIds",
                    )
                    .param("param", "sessionIds")
                })?;
            let delete_profile = p["deleteProfile"].as_bool().unwrap_or(false);
            let mut seen = std::collections::HashSet::with_capacity(raw_ids.len());
            let mut ordered_ids: Vec<String> = Vec::with_capacity(raw_ids.len());
            for item in raw_ids {
                if let Some(sid) = item.as_str().map(str::trim).filter(|id| !id.is_empty()) {
                    if seen.insert(sid.to_string()) {
                        ordered_ids.push(sid.to_string());
                    }
                }
            }
            let mut deleted: Vec<String> = Vec::new();
            let mut missing: Vec<String> = Vec::new();
            let mut failed: Vec<Value> = Vec::new();
            // Execute strictly sequentially in caller order so sessions sharing a worktree never race
            // archive hooks or `worktree_remove`, and the caller's active-last ordering is preserved.
            for sid in ordered_ids {
                hub.prepare_session_delete(&sid, delete_profile).await;
                let hub2 = hub.clone();
                let sid_clone = sid.clone();
                let res = tokio::task::spawn_blocking(move || {
                    hub2.delete_with_opts(&sid_clone, delete_profile)
                })
                .await?;
                match res {
                    Ok(()) => deleted.push(sid),
                    Err(e) => {
                        let app = e.chain().find_map(|c| c.downcast_ref::<AppError>());
                        if app.is_some_and(|a| a.code == error_codes::NOT_FOUND) {
                            missing.push(sid);
                        } else {
                            let mut entry = json!({
                                "sessionId": sid,
                                "error": e.to_string(),
                            });
                            if let Some(d) = app.and_then(|a| a.detail.clone()) {
                                entry["errorDetail"] = json!(d);
                            }
                            failed.push(entry);
                        }
                    }
                }
            }
            json!({
                "deleted": deleted,
                "missing": missing,
                "failed": failed,
            })
        }
        SESSION_RENAME => {
            let sid = s(&p, "sessionId")?.to_string();
            let title = s(&p, "title")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.rename(&sid, &title)).await??;
            Value::Null
        }
        PTY_INPUT => {
            let data = base64::engine::general_purpose::STANDARD.decode(s(&p, "data")?)?;
            hub.command(s(&p, "sessionId")?, AdapterCmd::PtyInput(data))?;
            Value::Null
        }
        PTY_SCROLL => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.info(&sid)?;
            let (lines, cancel) = (p["lines"].as_i64().unwrap_or(0), p["cancel"].as_bool().unwrap_or(false));
            let name = crate::tmux::session_name(&sid);
            match tokio::task::spawn_blocking(move || crate::tmux::scroll(&name, lines, cancel)).await? {
                Some((position, history)) => json!({ "inTmux": true, "position": position, "history": history }),
                None => json!({ "inTmux": false }),
            }
        }
        PTY_RESIZE => {
            hub.command(
                s(&p, "sessionId")?,
                AdapterCmd::PtyResize {
                    cols: p["cols"].as_u64().unwrap_or(80) as u16,
                    rows: p["rows"].as_u64().unwrap_or(24) as u16,
                },
            )?;
            Value::Null
        }
        _ => return Err(AppError::method_not_found(method).into()),
    })
}
