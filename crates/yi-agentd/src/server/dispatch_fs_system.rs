//! RPC dispatch for filesystem, code navigation, history, ports, stats, settings, proxy, relay, and daemon control.

use super::{agents, parse_agent_param, raw_agent_or_tool, s};
use crate::hub::Hub;
use anyhow::Result;
use yi_proto::*;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HistoryAgentFilter {
    All,
    Agent(AgentId),
    Empty,
}

/// Parse an optional `agent` / `tool` filter for `history.list`, distinguishing:
/// - absent/empty -> `All` (list all supported agents)
/// - syntactically valid `AgentId` (built-in or `acp:<slug>`) -> `Agent(aid)`
/// - legacy bare `"acp"` or non-AI workspace kind (`shell`/`files`/`browser`) -> `Empty`
/// - malformed filter string -> `INVALID_PARAMS` (`session.unknownTool`)
pub(super) fn parse_history_list_filter(p: &Value) -> Result<HistoryAgentFilter> {
    let Some(raw) = raw_agent_or_tool(p) else {
        return Ok(HistoryAgentFilter::All);
    };
    if raw == "acp" {
        return Ok(HistoryAgentFilter::Empty);
    }
    if let Some(k) = ToolKind::parse(raw) {
        return Ok(match AgentId::from_tool_kind(k, None) {
            Some(aid) => HistoryAgentFilter::Agent(aid),
            None => HistoryAgentFilter::Empty,
        });
    }
    if let Ok(aid) = AgentId::try_new(raw) {
        return Ok(HistoryAgentFilter::Agent(aid));
    }
    Err(AppError::coded(
        error_codes::INVALID_PARAMS,
        "session.unknownTool",
        format!("Unknown tool: {raw}"),
    )
    .param("tool", raw)
    .param("agent", raw)
    .into())
}

pub(super) async fn dispatch(
    hub: &Arc<Hub>,
    method: &str,
    p: Value,
) -> Result<Value> {
    use methods::*;
    Ok(match method {
        HELLO => {
            let hub2 = hub.clone();
            let (agent_list, tools, acp_list) = tokio::task::spawn_blocking(move || {
                // Run a single detection + account-summary pass and project legacy views directly from it.
                let settings = hub2.settings.read().unwrap().clone();
                let agent_list = hub2.agents.detect(&settings, &hub2.accounts, false);
                let tools = hub2.agents.legacy_tools_from_detected(&agent_list, &settings);
                let acp_list = hub2.agents.legacy_acp_agents_from_detected(&agent_list);
                (agent_list, tools, acp_list)
            })
            .await?;
            serde_json::to_value(HelloResult {
                protocol: PROTOCOL_VERSION,
                daemon_version: DAEMON_VERSION.into(),
                hostname: gethostname::gethostname().to_string_lossy().to_string(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
                home: crate::paths::home().display().to_string(),
                agents: agent_list,
                tools,
                acp_agents: acp_list,
                build_time: build_time(),
            })?
        }
        PING => json!({ "ok": true }),
        SETTINGS_UI_LANG => {
            let lang = s(&p, "lang")?.to_string();
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || hub2.set_ui_lang(&lang)).await??;
            Value::Null
        }
        FS_SEARCH => {
            let root = s(&p, "root")?.to_string();
            let q = p["query"].as_str().unwrap_or("").to_string();
            let limit = p["limit"].as_u64().unwrap_or(30).min(200) as usize;
            tokio::task::spawn_blocking(move || crate::fsapi::search(&root, &q, limit)).await??
        }
        NAV_DEFINITION => {
            let req = crate::code_nav::DefRequest {
                root: s(&p, "root")?.to_string(),
                path: p["path"].as_str().unwrap_or("").to_string(),
                line: p["line"].as_u64().unwrap_or(1).max(1) as usize,
                col: p["col"].as_u64().unwrap_or(0) as usize,
                symbol: p["symbol"].as_str().map(str::to_string),
                kind: p["kind"].as_str().map(str::to_string),
                path_text: p["pathText"].as_str().map(str::to_string),
                container: p["container"].as_str().map(str::to_string),
                content: p["content"].as_str().map(str::to_string),
                limit: p["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize,
            };
            tokio::task::spawn_blocking(move || crate::code_nav::definition(req)).await??
        }
        NAV_REFERENCES => {
            let req = crate::code_nav::RefRequest {
                root: s(&p, "root")?.to_string(),
                path: p["path"].as_str().unwrap_or("").to_string(),
                line: p["line"].as_u64().unwrap_or(1).max(1) as usize,
                col: p["col"].as_u64().unwrap_or(0) as usize,
                symbol: s(&p, "symbol")?.to_string(),
                content: p["content"].as_str().map(str::to_string),
                include_declaration: p["includeDeclaration"].as_bool().unwrap_or(false),
                context_lines: p["contextLines"].as_u64().unwrap_or(3).min(8) as usize,
                limit: p["limit"].as_u64().unwrap_or(200).clamp(1, 500) as usize,
            };
            tokio::task::spawn_blocking(move || crate::code_nav::references(req)).await??
        }
        PROXY_SET_HOSTS => {
            let hosts: Vec<yi_client::hosts::HostConfig> = serde_json::from_value(p["hosts"].clone())?;
            let known_hosts = p["knownHosts"].as_str().unwrap_or("").to_string();
            tokio::task::spawn_blocking(move || crate::proxy::set_hosts(hosts, &known_hosts)).await??;
            Value::Null
        }
        PROXY_LIST => tokio::task::spawn_blocking(crate::proxy::list).await?,
        HISTORY_LIST => {
            let envelope = p["envelope"].as_bool().unwrap_or(false);
            let settings = hub.settings.read().unwrap().clone();
            let agent = match parse_history_list_filter(&p)? {
                HistoryAgentFilter::All => None,
                HistoryAgentFilter::Agent(aid) if hub.agents.resolve(&aid, &settings).is_some() => {
                    Some(aid)
                }
                HistoryAgentFilter::Agent(_) | HistoryAgentFilter::Empty => {
                    return Ok(if envelope {
                        serde_json::to_value(HistoryListResponse {
                            entries: Vec::new(),
                            noise_count: 0,
                            from_cache: true,
                            syncing: false,
                            truncated: false,
                            elapsed_ms: 0,
                        })?
                    } else {
                        Value::Array(Vec::new())
                    });
                }
            };
            let opts = crate::history::HistoryListOpts {
                agent,
                cwd: p["cwd"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty()),
                since_ms: p["sinceMs"].as_i64().filter(|&v| v > 0),
                limit: p["limit"].as_u64().map(|n| n as usize),
                include_noise: p["includeNoise"].as_bool().unwrap_or(false),
                refresh: p["refresh"].as_bool().unwrap_or(false),
                cached_first: p["cachedFirst"].as_bool().unwrap_or(envelope),
                local_only: p["localOnly"].as_bool().unwrap_or(false),
            };
            let imported = hub.imported_external_ids();
            let resp = crate::history::list_query_with_registry(
                opts,
                Some(&hub.store),
                &hub.agents,
                &settings,
                Some(&hub.accounts),
                &imported,
            )
            .await;
            if envelope {
                serde_json::to_value(resp)?
            } else {
                serde_json::to_value(resp.entries)?
            }
        }
        HISTORY_READ => {
            let agent_id = parse_agent_param(&p)?;
            let id = s(&p, "id")?.to_string();
            let limit = p["limit"].as_u64().map(|n| (n as usize).clamp(1, 5000));
            let envelope = p["envelope"].as_bool().unwrap_or(false);
            let hub2 = hub.clone();
            let (evs, truncated, file_size) = tokio::task::spawn_blocking(move || {
                let settings = hub2.settings.read().unwrap().clone();
                let resolved = hub2.agents.resolve(&agent_id, &settings);
                if let Some(hist) = resolved.as_ref().and_then(|a| a.history()) {
                    return hist.read_limited(&id, limit);
                }
                Err(AppError::unsupported(
                    "history.resumeRequiredToView",
                    "Resume this session to view history for this tool",
                )
                .into())
            })
            .await??;
            let events: Vec<Event> = evs
                .into_iter()
                .enumerate()
                .map(|(i, body)| Event {
                    seq: i as i64 + 1,
                    ts: 0,
                    body,
                })
                .collect();
            if envelope {
                serde_json::to_value(HistoryReadResponse {
                    events,
                    truncated,
                    file_size,
                })?
            } else {
                serde_json::to_value(events)?
            }
        }
        HISTORY_IMPORT => {
            let launch = p["launch"].as_bool().unwrap_or(false);
            let items: Vec<HistoryImportItem> = if let Some(arr) = p.get("items") {
                serde_json::from_value(arr.clone())?
            } else {
                vec![serde_json::from_value(p.clone())?]
            };
            serde_json::to_value(hub.import_history(items, launch).await)?
        }
        FS_LIST => {
            let path = p["path"].as_str().unwrap_or("~").to_string();
            let show_hidden = p["showHidden"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::list(&path, show_hidden)).await??
        }
        FS_READ if p["image"].as_bool() == Some(true) => {
            let path = s(&p, "path")?.to_string();
            let (strict, probe) = (p["strict"].as_bool() == Some(true), p["probe"].as_bool() == Some(true));
            let if_unchanged = p["ifModified"].as_i64().zip(p["ifSize"].as_u64());
            tokio::task::spawn_blocking(move || crate::fsapi::read_image_if_changed(&path, strict, probe, if_unchanged)).await??
        }
        FS_READ if p["media"].is_string() => {
            let path = s(&p, "path")?.to_string();
            let media = p["media"].as_str().unwrap_or("").to_string();
            let strict = p["strict"].as_bool() == Some(true);
            let probe = p["probe"].as_bool() == Some(true);
            let offset = p["offset"].as_u64();
            let length = p["length"].as_u64();
            tokio::task::spawn_blocking(move || crate::fsapi::read_media(&path, &media, strict, probe, offset, length)).await??
        }
        FS_READ if p["raw"].as_bool() == Some(true) => {
            let path = s(&p, "path")?.to_string();
            let root = p["root"].as_str().map(str::to_string);
            if p["offset"].is_u64() || p["length"].is_u64() {
                let offset = p["offset"].as_u64().unwrap_or(0);
                let length = p["length"].as_u64().unwrap_or(1024 * 1024);
                tokio::task::spawn_blocking(move || crate::fsapi::read_raw_range(&path, root.as_deref(), offset, length)).await??
            } else {
                let if_unchanged = p["ifModified"].as_i64().zip(p["ifSize"].as_u64());
                tokio::task::spawn_blocking(move || crate::fsapi::read_raw_if_changed(&path, root.as_deref(), if_unchanged)).await??
            }
        }
        PORTS_LIST => tokio::task::spawn_blocking(crate::ports::list).await??,
        FS_GREP => {
            let root = s(&p, "root")?.to_string();
            let q = p["query"].as_str().unwrap_or("").to_string();
            let o = grep_opts(&p);
            let limit = p["limit"].as_u64().unwrap_or(500).min(20000) as usize;
            tokio::task::spawn_blocking(move || crate::fsapi::grep(&root, &q, &o, limit)).await??
        }
        FS_REPLACE => {
            let root = s(&p, "root")?.to_string();
            let q = p["query"].as_str().unwrap_or("").to_string();
            let o = grep_opts(&p);
            let dry = p["dryRun"].as_bool().unwrap_or(false);
            let files: Vec<crate::fsapi::ReplaceFile> = p["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|f| crate::fsapi::ReplaceFile {
                            path: f["path"].as_str().unwrap_or("").to_string(),
                            stat: f["stat"].as_array().and_then(|v| Some((v.first()?.as_i64()?, v.get(1)?.as_u64()?))),
                            only: f["matches"].as_array().map(|m| {
                                m.iter()
                                    .filter_map(|x| Some((x.get(0)?.as_u64()? as usize, x.get(1)?.as_u64()? as usize)))
                                    .collect()
                            }),
                            content: f["content"].as_str().map(str::to_string),
                        })
                        .collect()
                })
                .unwrap_or_default();
            tokio::task::spawn_blocking(move || crate::fsapi::replace(&root, &q, &o, &files, dry)).await??
        }
        FS_UPLOAD => {
            let path = s(&p, "path")?.to_string();
            let data = s(&p, "data")?.to_string();
            let ow = p["overwrite"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::upload(&path, &data, ow)).await??
        }
        FS_READ => {
            let path = s(&p, "path")?.to_string();
            let tail = p["tail"].as_bool().unwrap_or(false);
            let if_unchanged = p["ifModified"].as_i64().zip(p["ifSize"].as_u64());
            tokio::task::spawn_blocking(move || crate::fsapi::read_if_changed(&path, tail, if_unchanged)).await??
        }
        FS_READ_NOTEBOOK => {
            let path = s(&p, "path")?.to_string();
            let max_inline = p["maxInlineOutputBytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok());
            tokio::task::spawn_blocking(move || crate::fsapi::read_notebook(&path, max_inline)).await??
        }
        FS_READ_NOTEBOOK_OUTPUT => {
            let path = s(&p, "path")?.to_string();
            let ref_id = s(&p, "refId")?.to_string();
            let expected_etag = p["expectedEtag"].as_str().map(str::to_string);
            let expected_sha256 = p["sha256"]
                .as_str()
                .or_else(|| p["expectedSha256"].as_str())
                .map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::fsapi::read_notebook_output(
                    &path,
                    &ref_id,
                    expected_etag.as_deref(),
                    expected_sha256.as_deref(),
                )
            })
            .await??
        }
        FS_WRITE_NOTEBOOK => {
            let path = s(&p, "path")?.to_string();
            let content = s(&p, "content")?.to_string();
            let expected_etag = p["expectedEtag"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::fsapi::write_notebook(&path, &content, expected_etag.as_deref())
            })
            .await??
        }
        FS_WRITE => {
            let path = s(&p, "path")?.to_string();
            let content = s(&p, "content")?.to_string();
            let expect_modified = p["expectModified"].as_i64();
            let expect_size = p["expectSize"].as_u64();
            let create_only = p["createOnly"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::write(&path, &content, expect_modified, expect_size, create_only)).await??
        }
        FS_MKDIR => {
            let path = s(&p, "path")?.to_string();
            tokio::task::spawn_blocking(move || crate::fsapi::mkdir(&path)).await??
        }
        FS_RENAME => {
            let from = s(&p, "from")?.to_string();
            let to = s(&p, "to")?.to_string();
            tokio::task::spawn_blocking(move || crate::fsapi::rename(&from, &to)).await??
        }
        FS_DELETE => {
            let path = s(&p, "path")?.to_string();
            let recursive = p["recursive"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || crate::fsapi::delete(&path, recursive)).await??
        }
        FS_ROOTS => tokio::task::spawn_blocking(crate::fsapi::roots).await?,
        STATS_USAGE => {
            // The first time requires scanning Claude / Codex logs, so do it on a blocking thread
            let h = hub.clone();
            let q = crate::stats::UsageQuery {
                days: p["days"].as_i64(),
                from: p["from"].as_str().map(str::to_string),
                to: p["to"].as_str().map(str::to_string),
                all: p["all"].as_bool().unwrap_or(false),
                cwd: p["cwd"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
                tz_offset_min: p["tzOffset"].as_i64().unwrap_or(0),
            };
            tokio::task::spawn_blocking(move || crate::stats::usage_with_registry(&h.store, &h.agents, &q)).await??
        }
        SETTINGS_GET => serde_json::to_value(crate::mcp::redact(hub.settings.read().unwrap().clone()))?,
        SETTINGS_SET => {
            let hub2 = hub.clone();
            let p2 = p.clone();
            let (old, new) = tokio::task::spawn_blocking(move || hub2.update_settings(p2)).await??;
            hub.mcp_settings_changed(&old, &new);
            hub.browsers.settings_changed(&old, &new);
            if old.memory != new.memory {
                hub.memory_changed();
            }
            hub.agents.invalidate_detect_cache();
            if old.acp_agents != new.acp_agents {
                for prev in &old.acp_agents {
                    let changed = match new.acp_agents.iter().find(|n| n.id == prev.id) {
                        None => true,
                        Some(cur) => cur.command != prev.command || cur.args != prev.args,
                    };
                    if changed {
                        hub.invalidate_tool_commands(&format!("acp:{}", prev.id));
                    }
                }
            }
            if old.acp_agents != new.acp_agents || old.agents != new.agents || old.tools != new.tools {
                let hub3 = hub.clone();
                if let Ok(agent_list) = tokio::task::spawn_blocking(move || agents(&hub3, true)).await {
                    hub.agents_changed(agent_list);
                }
            }
            serde_json::to_value(crate::mcp::redact(new))?
        }
        RELAY_PAIRING => tokio::task::spawn_blocking(crate::relay::pairing_info).await??,
        RELAY_CONFIGURE => {
            let url = p["url"].as_str().unwrap_or("").to_string();
            let fp = p["fp"].as_str().map(str::to_string);
            let invite = p["invite"].as_str().map(str::to_string);
            let enabled = p["enabled"].as_bool().unwrap_or(true);
            let link = p["link"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::relay::configure(&url, fp.as_deref(), invite.as_deref(), enabled, link.as_deref())
            })
            .await??
        }
        RELAY_PAIR_START => tokio::task::spawn_blocking(crate::relay::pair_start).await??,
        RELAY_CLIENTS => tokio::task::spawn_blocking(crate::relay::clients).await??,
        RELAY_REVOKE => {
            let id = s(&p, "id")?.to_string();
            tokio::task::spawn_blocking(move || crate::relay::revoke(&id)).await??
        }
        RELAY_RENAME_CLIENT => {
            let id = s(&p, "id")?.to_string();
            let name = s(&p, "name")?.to_string();
            tokio::task::spawn_blocking(move || crate::relay::rename_client(&id, &name)).await??
        }
        RELAY_RESET => tokio::task::spawn_blocking(crate::relay::reset).await??,
        RELAY_INVITE => crate::relay::invite().await?,
        DAEMON_SHUTDOWN => {
            hub.shutdown.notify_waiters();
            Value::Null
        }
        _ => return Err(AppError::method_not_found(method).into()),
    })
}

/// Search options shared by fs.grep and fs.replace
fn grep_opts(p: &Value) -> crate::fsapi::GrepOpts {
    let overrides = p["overrides"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let text = v.as_str()?;
                    if k.is_empty()
                        || k.contains('\0')
                        || k.split(['/', '\\']).any(|c| c == "..")
                        || std::path::Path::new(k).is_absolute()
                        || text.len() > 2 * 1024 * 1024
                    {
                        return None;
                    }
                    Some((k.clone(), text.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    crate::fsapi::GrepOpts {
        case_sensitive: p["caseSensitive"].as_bool().unwrap_or(false),
        whole_word: p["wholeWord"].as_bool().unwrap_or(false),
        regex: p["regex"].as_bool().unwrap_or(false),
        include: p["include"].as_str().unwrap_or("").to_string(),
        exclude: p["exclude"].as_str().unwrap_or("").to_string(),
        paths: p["paths"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()),
        replace: p["replace"].as_str().map(str::to_string),
        preserve_case: p["preserveCase"].as_bool().unwrap_or(false),
        overrides,
    }
}
