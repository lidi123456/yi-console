//! RPC dispatch for Computer Use, AI Browser, Memory, and Console confirmation methods.

use super::s;
use crate::hub::Hub;
use anyhow::Result;
use yi_proto::*;
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) async fn dispatch(
    hub: &Arc<Hub>,
    local: bool,
    method: &str,
    p: Value,
) -> Result<Value> {
    use methods::*;
    Ok(match method {
        COMPUTER_USE_STATUS => hub.desktop.status_checked(p["sessionId"].as_str()).await,
        COMPUTER_USE_TARGETS => serde_json::to_value(hub.desktop.targets().await?)?,
        // Handled in serve_conn, which knows the peer and its process id
        COMPUTER_USE_MCP => return Err(AppError::forbidden("server.desktopProxyLocalOnly", "Desktop proxy accepts local connections only").into()),
        BROWSER_USE_STATUS => hub.browser_status(p["sessionId"].as_str()),
        BROWSER_VIEW_INPUT => {
            let events = p["events"].as_array().cloned().unwrap_or_default();
            hub.browsers.input(s(&p, "sessionId")?, &events).await?;
            Value::Null
        }
        BROWSER_INSPECT_TOGGLE => {
            let sid = s(&p, "sessionId")?.to_string();
            let enabled = p["enabled"].as_bool().unwrap_or(false);
            hub.browsers.inspect_toggle(&sid, enabled).await?
        }
        BROWSER_INSPECT_PICK => {
            let sid = s(&p, "sessionId")?.to_string();
            let x = p["x"].as_f64().unwrap_or(0.0);
            let y = p["y"].as_f64().unwrap_or(0.0);
            hub.browsers.inspect_pick(&sid, x, y).await?
        }
        BROWSER_PROFILES_LIST => {
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || hub2.list_browser_profiles()).await??;
            serde_json::to_value(list)?
        }
        BROWSER_PROFILES_CREATE => {
            let clone_src = p["cloneFrom"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let hub2 = hub.clone();
            let p2 = p.clone();
            let v = tokio::task::spawn_blocking(move || hub2.create_browser_profile(&p2)).await??;
            if let Some(src) = clone_src.as_deref() {
                hub.browsers.snapshot_live_cookies_to_clone(src, &v.profile.id).await;
            }
            serde_json::to_value(v)?
        }
        BROWSER_PROFILES_UPDATE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            let p2 = p.clone();
            let v = tokio::task::spawn_blocking(move || hub2.update_browser_profile(&id, &p2)).await??;
            serde_json::to_value(v)?
        }
        BROWSER_PROFILES_DELETE => {
            let id = s(&p, "id")?.to_string();
            let force = p["force"].as_bool().unwrap_or(false);
            hub.delete_browser_profile(&id, force).await?;
            Value::Null
        }
        BROWSER_SESSION_UPDATE => {
            let sid = s(&p, "sessionId")?.to_string();
            let info = hub.update_browser_session_for_peer(&sid, &p, local).await?;
            serde_json::to_value(info)?
        }
        BROWSER_SESSION_TABS => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.browser_session_tabs(&sid, &p).await?
        }
        BROWSER_SESSION_COOKIES => {
            let sid = if p["profileId"].as_str().is_some_and(|x| !x.trim().is_empty()) {
                p["sessionId"].as_str().unwrap_or("").to_string()
            } else {
                s(&p, "sessionId")?.to_string()
            };
            hub.browser_session_cookies(&sid, &p).await?
        }
        BROWSER_SESSION_CLEAR_DATA => {
            let sid = if p["profileId"].as_str().is_some_and(|x| !x.trim().is_empty()) {
                p["sessionId"].as_str().unwrap_or("").to_string()
            } else {
                s(&p, "sessionId")?.to_string()
            };
            hub.browser_session_clear_data(&sid, &p).await?
        }
        BROWSER_SESSION_DOWNLOADS => {
            let sid = if p["profileId"].as_str().is_some_and(|x| !x.trim().is_empty()) {
                p["sessionId"].as_str().unwrap_or("").to_string()
            } else {
                s(&p, "sessionId")?.to_string()
            };
            hub.browser_session_downloads(&sid, &p).await?
        }
        BROWSER_SESSION_DEVTOOLS => {
            let sid = s(&p, "sessionId")?.to_string();
            hub.browser_session_devtools(&sid).await?
        }
        BROWSER_BOOKMARKS_LIST => {
            let hub2 = hub.clone();
            let list = tokio::task::spawn_blocking(move || hub2.list_browser_bookmarks()).await??;
            serde_json::to_value(list)?
        }
        BROWSER_BOOKMARKS_CREATE => {
            let hub2 = hub.clone();
            let p2 = p.clone();
            let bm = tokio::task::spawn_blocking(move || hub2.create_browser_bookmark(&p2)).await??;
            serde_json::to_value(bm)?
        }
        BROWSER_BOOKMARKS_UPDATE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            let p2 = p.clone();
            let bm = tokio::task::spawn_blocking(move || hub2.update_browser_bookmark(&id, &p2)).await??;
            serde_json::to_value(bm)?
        }
        BROWSER_BOOKMARKS_DELETE => {
            let id = s(&p, "id")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.delete_browser_bookmark(&id)).await??;
            Value::Null
        }
        BROWSER_USE_MCP => return Err(AppError::forbidden("server.browserProxyLocalOnly", "Browser proxy accepts local connections only").into()),
        MEMORY_MCP => return Err(AppError::forbidden("server.memoryProxyLocalOnly", "Memory proxy accepts local connections only").into()),
        MEMORY_LIST => {
            let h = hub.clone();
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let pkey = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let settings = hub.settings.read().unwrap().memory.clone();
            let snap = tokio::task::spawn_blocking(move || h.memories.store.list(cwd.as_deref(), pkey.as_deref())).await?;
            let mut val = serde_json::to_value(snap)?;
            val["settings"] = serde_json::to_value(settings)?;
            val
        }
        MEMORY_GET => {
            let h = hub.clone();
            let scope: MemoryScope = serde_json::from_value(p["scope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
            })?;
            let pkey = p["projectKey"].as_str().map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let id = s(&p, "id")?.to_string();
            let entry = tokio::task::spawn_blocking(move || h.memories.store.get(scope, pkey.as_deref(), cwd.as_deref(), &id)).await??;
            serde_json::to_value(entry)?
        }
        MEMORY_SAVE => {
            let h = hub.clone();
            let scope: MemoryScope = serde_json::from_value(p["scope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
            })?;
            let project_key = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let id = s(&p, "id")?.trim().to_string();
            let prev_id = p["prevId"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let title = p["title"].as_str().map(str::to_string);
            let description = p["description"].as_str().map(str::to_string);
            let mode: Option<MemoryMode> = if p["mode"].is_null() {
                None
            } else {
                Some(serde_json::from_value(p["mode"].clone()).map_err(|_| {
                    AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidMode", "Invalid mode (expected on-demand or always)")
                })?)
            };
            let tags: Option<Vec<String>> = p["tags"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            let content = p["content"]
                .as_str()
                .ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: content").param("param", "content")
                })?
                .to_string();
            let out = tokio::task::spawn_blocking(move || {
                h.memories.store.save(crate::memory::store::SaveInput {
                    scope,
                    project_key,
                    cwd,
                    id,
                    prev_id,
                    title,
                    description,
                    mode,
                    tags,
                    content,
                })
            })
            .await??;
            hub.memory_changed();
            json!({ "entry": out.entry, "undoId": out.undo_id })
        }
        MEMORY_DELETE => {
            let h = hub.clone();
            let scope: MemoryScope = serde_json::from_value(p["scope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
            })?;
            let pkey = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let id = s(&p, "id")?.trim().to_string();
            let out = tokio::task::spawn_blocking(move || h.memories.store.delete(scope, pkey.as_deref(), cwd.as_deref(), &id)).await??;
            hub.memory_changed();
            json!({ "undoId": out.undo_id })
        }
        MEMORY_MOVE => {
            let h = hub.clone();
            let from_scope: MemoryScope = serde_json::from_value(p["fromScope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.invalidParam", "Invalid parameter: fromScope").param("param", "fromScope")
            })?;
            let from_key = p["fromProjectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let id = s(&p, "id")?.trim().to_string();
            let to_scope: MemoryScope = serde_json::from_value(p["toScope"].clone()).map_err(|_| {
                AppError::coded(error_codes::INVALID_PARAMS, "common.invalidParam", "Invalid parameter: toScope").param("param", "toScope")
            })?;
            let to_key = p["toProjectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let new_id = p["newId"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let out = tokio::task::spawn_blocking(move || {
                h.memories.store.move_entry(
                    from_scope,
                    from_key.as_deref(),
                    &id,
                    to_scope,
                    to_key.as_deref(),
                    cwd.as_deref(),
                    new_id.as_deref(),
                )
            })
            .await??;
            hub.memory_changed();
            json!({ "entry": out.entry, "undoId": out.undo_id })
        }
        MEMORY_UNDO => {
            let h = hub.clone();
            let undo_id = s(&p, "undoId")?.trim().to_string();
            let out = tokio::task::spawn_blocking(move || h.memories.store.undo(&undo_id)).await??;
            hub.memory_changed();
            json!({ "ok": true, "action": out.action, "scope": out.scope, "projectKey": out.project_key, "id": out.id })
        }
        MEMORY_RESOLVE_PENDING => {
            let h = hub.clone();
            let pending_id = s(&p, "pendingId")?.trim().to_string();
            let approve = p["approve"].as_bool().unwrap_or(false);
            let scope_override: Option<MemoryScope> = if p["scope"].is_null() {
                None
            } else {
                Some(serde_json::from_value(p["scope"].clone()).map_err(|_| {
                    AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidScope", "Invalid scope (expected global or project)")
                })?)
            };
            let project_key_override = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let id_override = p["id"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let title_override = p["title"].as_str().map(str::to_string);
            let description_override = p["description"].as_str().map(str::to_string);
            let mode_override: Option<MemoryMode> = if p["mode"].is_null() {
                None
            } else {
                Some(serde_json::from_value(p["mode"].clone()).map_err(|_| {
                    AppError::coded(error_codes::INVALID_PARAMS, "memory.invalidMode", "Invalid mode (expected on-demand or always)")
                })?)
            };
            let tags_override: Option<Vec<String>> = p["tags"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
            let content_override = p["content"].as_str().map(str::to_string);
            let entry = tokio::task::spawn_blocking(move || {
                h.memories.store.resolve_pending(
                    &pending_id,
                    approve,
                    scope_override,
                    project_key_override,
                    id_override,
                    title_override,
                    description_override,
                    mode_override,
                    tags_override,
                    content_override,
                )
            })
            .await??;
            hub.memory_changed();
            json!({ "ok": true, "entry": entry })
        }
        MEMORY_PREVIEW => {
            let h = hub.clone();
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let pkey = p["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
            let settings = hub.settings.read().unwrap().memory.clone();
            let preview = tokio::task::spawn_blocking(move || {
                h.memories
                    .store
                    .build_l0_preview(cwd.as_deref(), pkey.as_deref(), &settings, false)
            })
            .await?;
            serde_json::to_value(preview)?
        }
        CONSOLE_RESOLVE_CONFIRM => {
            let confirm_id = s(&p, "confirmId")?.trim().to_string();
            let approve = p["approve"].as_bool().unwrap_or(false);
            hub.console_mcp.resolve_confirm(hub, &confirm_id, approve).await?
        }
        CONSOLE_PENDING_CONFIRMS => {
            let sid = p["sessionId"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty());
            serde_json::to_value(hub.console_mcp.list_pending_confirms(sid))?
        }
        MEMORY_SCAN_IMPORT => {
            let h = hub.clone();
            let cwd = p["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
            let (candidates, project) = tokio::task::spawn_blocking(move || {
                h.memories.store.scan_import_with_agents(cwd.as_deref(), h.agents.builtins())
            })
            .await?;
            json!({ "candidates": candidates, "project": project })
        }
        MEMORY_IMPORT => {
            let h = hub.clone();
            let items = p["items"]
                .as_array()
                .cloned()
                .ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "common.missingParam", "Missing parameter: items").param("param", "items")
                })?;
            let (imported, skipped) = tokio::task::spawn_blocking(move || -> Result<(usize, usize)> {
                let mut imported = 0usize;
                let mut skipped = 0usize;
                for it in items {
                    let scope: MemoryScope = serde_json::from_value(it["scope"].clone()).unwrap_or(MemoryScope::Project);
                    let project_key = it["projectKey"].as_str().filter(|x| !x.trim().is_empty()).map(str::to_string);
                    let cwd = it["cwd"].as_str().filter(|x| !x.trim().is_empty()).map(std::path::PathBuf::from);
                    let id = it["id"].as_str().unwrap_or("").trim().to_string();
                    let overwrite = it["overwrite"].as_bool().unwrap_or(false);
                    if id.is_empty() {
                        skipped += 1;
                        continue;
                    }
                    if !overwrite && h.memories.store.get(scope, project_key.as_deref(), cwd.as_deref(), &id).is_ok() {
                        skipped += 1;
                        continue;
                    }
                    let title = it["title"].as_str().map(str::to_string);
                    let description = it["description"].as_str().map(str::to_string);
                    let mode: Option<MemoryMode> = if it["mode"].is_null() {
                        None
                    } else {
                        serde_json::from_value(it["mode"].clone()).ok()
                    };
                    let tags: Option<Vec<String>> = it["tags"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect());
                    let content = it["content"].as_str().unwrap_or("").to_string();
                    if content.trim().is_empty() {
                        skipped += 1;
                        continue;
                    }
                    h.memories.store.save(crate::memory::store::SaveInput {
                        scope,
                        project_key,
                        cwd,
                        id,
                        prev_id: None,
                        title,
                        description,
                        mode,
                        tags,
                        content,
                    })?;
                    imported += 1;
                }
                Ok((imported, skipped))
            })
            .await??;
            if imported > 0 {
                hub.memory_changed();
            }
            json!({ "imported": imported, "skipped": skipped })
        }
        MEMORY_REBIND_PROJECT => {
            let h = hub.clone();
            let project_key = s(&p, "projectKey")?.trim().to_string();
            let cwd = std::path::PathBuf::from(s(&p, "cwd")?);
            let info = tokio::task::spawn_blocking(move || h.memories.store.rebind_project(&project_key, &cwd)).await??;
            hub.memory_changed();
            serde_json::to_value(info)?
        }
        _ => return Err(AppError::method_not_found(method).into()),
    })
}
