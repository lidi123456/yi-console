//! Level-1 native JSONL session log truncation and cloning helpers (used by `AgentHistory::clone_truncate_native_history`).

use crate::agents::AgentHistory;
use crate::hub::Hub;
use serde_json::Value;
use yi_proto::SessionInfo;

/// Wire schema family of a JSONL session transcript file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonlRewindFormat {
    /// Per-project session JSONL (`{"type":"user"|"assistant","sessionId":...,"message":{...}}`),
    /// aborting when an unclosed `tool_use` block remains open at the cut boundary.
    ProjectMessages,
    /// Rollout event JSONL (`{"type":"session_meta"|"event_msg"|"response_item"|"turn_context",...}`),
    /// stripping turn-N prelude items and preserving rollout filename prefixes.
    RolloutEvents,
    /// Flat role-tagged message JSONL (`{"type":"message","role":"user"|"assistant","sessionId":...}`).
    FlatMessages,
}

/// Best-effort Level-1 native session log clone + truncation for JSONL-based agents:
/// stops cleanly before the `(keep_user_turns + 1)`-th real user turn and rewrites
/// session id metadata so the resumed agent keeps native tool context and prompt cache.
pub fn truncate_native_jsonl_content(
    format: JsonlRewindFormat,
    raw: &str,
    keep_user_turns: usize,
    new_ext_id: &str,
) -> Option<String> {
    if keep_user_turns == 0 {
        return None;
    }
    let mut kept_lines: Vec<String> = Vec::new();
    let mut seen_users = 0usize;
    let mut rollout_turn_prelude_idx: Option<usize> = None;
    let mut has_open_tool_use = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(mut val) = serde_json::from_str::<Value>(trimmed) else {
            kept_lines.push(line.to_string());
            continue;
        };

        let is_user_turn = match format {
            JsonlRewindFormat::RolloutEvents => {
                if val["type"].as_str() == Some("event_msg") {
                    let pl = &val["payload"];
                    match pl["type"].as_str() {
                        Some("user_message") => pl["message"]
                            .as_str()
                            .map(str::trim)
                            .is_some_and(|t| !t.is_empty() && !t.starts_with('<')),
                        Some("item_completed") if pl["item"]["type"].as_str() == Some("UserMessage") => true,
                        _ => false,
                    }
                } else {
                    false
                }
            }
            JsonlRewindFormat::ProjectMessages => {
                let sidechain = val["isSidechain"].as_bool().unwrap_or(false);
                let is_meta = val["isMeta"].as_bool().unwrap_or(false);
                if !sidechain && !is_meta && val["type"].as_str() == Some("user") {
                    let c = &val["message"]["content"];
                    if let Some(s) = c.as_str() {
                        let t = s.trim();
                        !t.is_empty() && !t.starts_with("<local-command") && !t.starts_with("<command-")
                    } else if let Some(arr) = c.as_array() {
                        !arr.is_empty() && !arr.iter().all(|b| b["type"].as_str() == Some("tool_result"))
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            JsonlRewindFormat::FlatMessages => {
                val["type"].as_str() == Some("message") && val["role"].as_str() == Some("user")
            }
        };

        if is_user_turn {
            if seen_users >= keep_user_turns {
                if format == JsonlRewindFormat::RolloutEvents {
                    if let Some(cut) = rollout_turn_prelude_idx {
                        kept_lines.truncate(cut);
                    }
                }
                break;
            }
            seen_users += 1;
            rollout_turn_prelude_idx = None;
        } else if format == JsonlRewindFormat::RolloutEvents {
            let is_prelude = val["type"].as_str() == Some("turn_context")
                || (val["type"].as_str() == Some("response_item")
                    && val["payload"]["type"].as_str() == Some("message")
                    && val["payload"]["role"].as_str() == Some("user"));
            if is_prelude {
                if rollout_turn_prelude_idx.is_none() {
                    rollout_turn_prelude_idx = Some(kept_lines.len());
                }
            } else if matches!(val["type"].as_str(), Some("response_item" | "event_msg")) {
                rollout_turn_prelude_idx = None;
            }
        }

        if format == JsonlRewindFormat::ProjectMessages
            && !val["isSidechain"].as_bool().unwrap_or(false)
        {
            match val["type"].as_str() {
                Some("assistant") => {
                    has_open_tool_use = val["message"]["content"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|b| b["type"].as_str() == Some("tool_use")));
                }
                Some("user") => {
                    has_open_tool_use = false;
                }
                _ => {}
            }
        }

        match format {
            JsonlRewindFormat::RolloutEvents => {
                if val["type"].as_str() == Some("session_meta") {
                    if let Some(obj) = val["payload"].as_object_mut() {
                        obj.insert("id".into(), Value::String(new_ext_id.to_string()));
                    }
                }
            }
            JsonlRewindFormat::ProjectMessages | JsonlRewindFormat::FlatMessages => {
                if let Some(obj) = val.as_object_mut() {
                    if obj.contains_key("sessionId") {
                        obj.insert("sessionId".into(), Value::String(new_ext_id.to_string()));
                    }
                }
            }
        }
        if let Ok(s) = serde_json::to_string(&val) {
            kept_lines.push(s);
        }
    }

    if seen_users < keep_user_turns || kept_lines.is_empty() || has_open_tool_use {
        return None;
    }
    let mut body = kept_lines.join("\n");
    body.push('\n');
    Some(body)
}

/// Clone and truncate an agent's native JSONL transcript file located through its own `AgentHistory`.
pub fn clone_truncated_native_history(
    history: &dyn AgentHistory,
    format: JsonlRewindFormat,
    hub: &Hub,
    info: &SessionInfo,
    keep_user_turns: usize,
) -> Option<String> {
    if keep_user_turns == 0 {
        return None;
    }
    let old_ext_id = info.external_id.as_deref().filter(|s| !s.is_empty())?;
    let data_dir = info
        .account_id
        .as_deref()
        .zip(info.agent_id())
        .map(|(aid, agent)| hub.accounts.profile_home(&agent, aid))
        .filter(|p| p.is_dir());
    let src_path = history
        .session_file(old_ext_id, data_dir.as_deref())
        .or_else(|| history.session_file(old_ext_id, None))?;
    let raw = std::fs::read_to_string(&src_path).ok()?;
    let new_ext_id = uuid::Uuid::new_v4().to_string();
    let body = truncate_native_jsonl_content(format, &raw, keep_user_turns, &new_ext_id)?;
    let parent = src_path.parent()?;
    let dst_name = match format {
        JsonlRewindFormat::RolloutEvents => {
            let stem = src_path.file_stem()?.to_string_lossy();
            if let Some(replaced) = stem.strip_suffix(old_ext_id) {
                format!("{replaced}{new_ext_id}.jsonl")
            } else {
                format!("rollout-fork-{new_ext_id}.jsonl")
            }
        }
        JsonlRewindFormat::ProjectMessages | JsonlRewindFormat::FlatMessages => {
            format!("{new_ext_id}.jsonl")
        }
    };
    let dst_path = parent.join(dst_name);
    std::fs::write(&dst_path, body).ok()?;
    crate::util::restrict_file(&dst_path);
    Some(new_ext_id)
}
