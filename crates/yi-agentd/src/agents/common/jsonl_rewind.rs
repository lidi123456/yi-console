//! Level-1 native JSONL session log truncation and cloning helpers (used by `AgentHistory::clone_truncate_native_history`).

use crate::hub::Hub;
use serde_json::Value;
use yi_proto::{SessionInfo, ToolKind};

/// Best-effort Level-1 native session log clone + truncation for JSONL-based agents
/// (Claude, Codex, Qoder, CodeBuddy): clones the session file into a fresh UUID filename in
/// the same directory, stopping cleanly before the `(keep_user_turns + 1)`-th real user turn and
/// rewriting session id metadata so the resumed agent keeps native tool context and prompt cache.
pub fn truncate_native_jsonl_content(
    tool: ToolKind,
    raw: &str,
    keep_user_turns: usize,
    new_ext_id: &str,
) -> Option<String> {
    if keep_user_turns == 0 {
        return None;
    }
    let mut kept_lines: Vec<String> = Vec::new();
    let mut seen_users = 0usize;
    let mut codex_turn_prelude_idx: Option<usize> = None;
    let mut claude_has_open_tool_use = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(mut val) = serde_json::from_str::<Value>(trimmed) else {
            kept_lines.push(line.to_string());
            continue;
        };

        let is_user_turn = match tool {
            ToolKind::Codex => {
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
            ToolKind::Claude | ToolKind::Qoder => {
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
            ToolKind::Codebuddy => {
                val["type"].as_str() == Some("message") && val["role"].as_str() == Some("user")
            }
            _ => false,
        };

        if is_user_turn {
            if seen_users >= keep_user_turns {
                if tool == ToolKind::Codex {
                    if let Some(cut) = codex_turn_prelude_idx {
                        kept_lines.truncate(cut);
                    }
                }
                break;
            }
            seen_users += 1;
            codex_turn_prelude_idx = None;
        } else if tool == ToolKind::Codex {
            let is_prelude = val["type"].as_str() == Some("turn_context")
                || (val["type"].as_str() == Some("response_item")
                    && val["payload"]["type"].as_str() == Some("message")
                    && val["payload"]["role"].as_str() == Some("user"));
            if is_prelude {
                if codex_turn_prelude_idx.is_none() {
                    codex_turn_prelude_idx = Some(kept_lines.len());
                }
            } else if matches!(val["type"].as_str(), Some("response_item" | "event_msg")) {
                codex_turn_prelude_idx = None;
            }
        }

        if matches!(tool, ToolKind::Claude | ToolKind::Qoder)
            && !val["isSidechain"].as_bool().unwrap_or(false)
        {
            match val["type"].as_str() {
                Some("assistant") => {
                    claude_has_open_tool_use = val["message"]["content"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|b| b["type"].as_str() == Some("tool_use")));
                }
                Some("user") => {
                    claude_has_open_tool_use = false;
                }
                _ => {}
            }
        }

        match tool {
            ToolKind::Codex => {
                if val["type"].as_str() == Some("session_meta") {
                    if let Some(obj) = val["payload"].as_object_mut() {
                        obj.insert("id".into(), Value::String(new_ext_id.to_string()));
                    }
                }
            }
            ToolKind::Claude | ToolKind::Qoder | ToolKind::Codebuddy => {
                if let Some(obj) = val.as_object_mut() {
                    if obj.contains_key("sessionId") {
                        obj.insert("sessionId".into(), Value::String(new_ext_id.to_string()));
                    }
                }
            }
            _ => {}
        }
        if let Ok(s) = serde_json::to_string(&val) {
            kept_lines.push(s);
        }
    }

    if seen_users < keep_user_turns || kept_lines.is_empty() || claude_has_open_tool_use {
        return None;
    }
    let mut body = kept_lines.join("\n");
    body.push('\n');
    Some(body)
}

pub fn clone_truncated_native_history_for_tool(
    tool: ToolKind,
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
    let src_path = crate::history::find_tool_file_in(tool, old_ext_id, data_dir.as_deref())
        .or_else(|| crate::history::session_file(tool, old_ext_id))?;
    let raw = std::fs::read_to_string(&src_path).ok()?;
    let new_ext_id = uuid::Uuid::new_v4().to_string();
    let body = truncate_native_jsonl_content(tool, &raw, keep_user_turns, &new_ext_id)?;
    let parent = src_path.parent()?;
    let dst_name = match tool {
        ToolKind::Codex => {
            let stem = src_path.file_stem()?.to_string_lossy();
            if let Some(replaced) = stem.strip_suffix(old_ext_id) {
                format!("{replaced}{new_ext_id}.jsonl")
            } else {
                format!("rollout-fork-{new_ext_id}.jsonl")
            }
        }
        _ => format!("{new_ext_id}.jsonl"),
    };
    let dst_path = parent.join(dst_name);
    std::fs::write(&dst_path, body).ok()?;
    crate::util::restrict_file(&dst_path);
    Some(new_ext_id)
}
