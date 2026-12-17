//! GitHub Copilot CLI local session history scanning (`session-state/<id>/{workspace.yaml,events.jsonl}`).

use crate::agents::common::{is_safe_session_id, non_empty_str};
use crate::history::{mtime_ms, scan_indexed_files, session_not_found};
use crate::store::CachedHistoryRow;
use crate::util::{parse_iso, truncate};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use yi_proto::*;

#[derive(Default, Debug, Clone)]
pub(crate) struct WorkspaceMeta {
    pub(crate) id: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) git_root: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) updated_at: Option<i64>,
}

/// Minimal dependency-free parser for top-level keys in Copilot's `workspace.yaml`.
/// Ignores indented nested mappings and YAML block scalar indicators (`|` / `>`).
pub(crate) fn parse_workspace_yaml(text: &str) -> WorkspaceMeta {
    let mut meta = WorkspaceMeta::default();
    for line in text.lines() {
        // Only accept unindented top-level keys so nested objects (e.g. `repository:\n  id:`) never overwrite them.
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, raw_v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let raw_val = raw_v.trim();
        if matches!(raw_val, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            continue;
        }
        let val = unquote_yaml(raw_val);
        if val.is_empty() || val == "null" || val == "~" {
            continue;
        }
        match key {
            "id" => meta.id = Some(val),
            "cwd" => meta.cwd = Some(val),
            "git_root" => meta.git_root = Some(val),
            "branch" => meta.branch = Some(val),
            "summary" => meta.summary = Some(val),
            "updated_at" => meta.updated_at = parse_iso(&val),
            _ => {}
        }
    }
    meta
}

fn unquote_yaml(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw[1..raw.len() - 1].to_string())
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].replace("''", "'")
    } else {
        raw.to_string()
    }
}

pub(crate) fn copilot_home() -> PathBuf {
    if let Some(dir) = crate::tools::host_env_var("COPILOT_HOME") {
        return crate::paths::expand(&dir);
    }
    crate::paths::home().join(".copilot")
}

/// All Copilot `session-state` roots (host default + every isolated account profile).
pub(crate) fn copilot_session_roots() -> Vec<PathBuf> {
    let mut roots = vec![copilot_home().join("session-state")];
    let acct_dir = crate::paths::base_dir().join("accounts").join(super::ID);
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let p = e.path().join("home").join("session-state");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
}

pub(crate) fn find_session_events_in(base: &Path, external_id: &str) -> Option<PathBuf> {
    if !is_safe_session_id(external_id) {
        return None;
    }
    let direct = base.join("session-state").join(external_id).join("events.jsonl");
    if direct.is_file() {
        return Some(direct);
    }
    let alt = base.join(external_id).join("events.jsonl");
    alt.is_file().then_some(alt)
}

/// Strictly honors `data_dir` when provided (never falls back to global roots when isolated).
pub(crate) fn find_session_events(external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
    if !is_safe_session_id(external_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        return find_session_events_in(dir, external_id);
    }
    let mut candidates: Vec<PathBuf> = copilot_session_roots()
        .into_iter()
        .map(|r| r.join(external_id).join("events.jsonl"))
        .filter(|p| p.is_file())
        .collect();
    if let Some(cached) = crate::history::lookup_cached_path(super::ID, external_id) {
        if cached.file_name().and_then(|s| s.to_str()) == Some("events.jsonl")
            && cached.is_file()
            && !candidates.contains(&cached)
        {
            candidates.push(cached);
        }
    }
    crate::history::newest_matching_file(candidates)
}

/// Strictly honors `data_dir` when provided (never falls back to global roots when isolated).
pub(crate) fn session_exists(external_id: &str, data_dir: Option<&Path>) -> bool {
    if !is_safe_session_id(external_id) {
        return false;
    }
    if let Some(dir) = data_dir {
        let sdir = dir.join("session-state").join(external_id);
        return sdir.join("events.jsonl").is_file() || sdir.join("workspace.yaml").is_file();
    }
    for root in copilot_session_roots() {
        let sdir = root.join(external_id);
        if sdir.join("events.jsonl").is_file() || sdir.join("workspace.yaml").is_file() {
            return true;
        }
    }
    false
}

fn stream_user_message_preview(events_path: &Path) -> (String, u64) {
    let Ok(f) = File::open(events_path) else {
        return (String::new(), 0);
    };
    let mut first = String::new();
    let mut count = 0u64;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if !line.contains("\"user.message\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["type"].as_str() != Some("user.message") {
            continue;
        }
        let body = non_empty_str(&v["data"]["content"])
            .or_else(|| non_empty_str(&v["data"]["text"]))
            .or_else(|| non_empty_str(&v["data"]["prompt"]))
            .unwrap_or("");
        if !body.is_empty() {
            count += 1;
            if first.is_empty() {
                first = truncate(body, 100);
            }
        }
    }
    (first, count)
}

fn copilot_index_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in copilot_session_roots() {
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let dir = entry.path();
            let dir_id = entry.file_name().to_string_lossy().to_string();
            if !is_safe_session_id(&dir_id) {
                continue;
            }
            let ev_path = dir.join("events.jsonl");
            let ws_path = dir.join("workspace.yaml");
            if ev_path.is_file() {
                out.push(ev_path);
            } else if ws_path.is_file() {
                out.push(ws_path);
            }
        }
    }
    out
}

fn scan_copilot_entry(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let dir = p.parent()?;
    let dir_id = dir.file_name()?.to_string_lossy().to_string();
    if !is_safe_session_id(&dir_id) {
        return None;
    }
    let ws_path = dir.join("workspace.yaml");
    let ev_path = dir.join("events.jsonl");
    let meta = std::fs::read_to_string(&ws_path)
        .map(|t| parse_workspace_yaml(&t))
        .unwrap_or_default();
    let updated_at = meta
        .updated_at
        .or_else(|| mtime_ms(&ev_path))
        .or_else(|| mtime_ms(&ws_path))
        .unwrap_or(mtime);
    let (first_msg, ucnt) = stream_user_message_preview(&ev_path);
    let title = meta
        .summary
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate(s.trim(), 100))
        .unwrap_or(first_msg);
    let file_size = if ev_path.is_file() {
        Some(if p == ev_path {
            size
        } else {
            std::fs::metadata(&ev_path).map(|m| m.len()).unwrap_or(size)
        })
    } else {
        None
    };
    let agent = AgentId::builtin(super::ID);
    Some(HistoryEntry {
        agent: Some(agent.clone()),
        tool: agent.legacy_tool_fallback(),
        id: dir_id,
        cwd: meta.cwd.unwrap_or_default(),
        title,
        updated_at,
        message_count: Some(ucnt),
        readable: ev_path.is_file(),
        imported_session_id: None,
        project_root: meta.git_root,
        branch: meta.branch,
        file_size,
        noise: ucnt == 0,
    })
}

pub(crate) fn scan_copilot_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, copilot_index_files(), index, since_ms, scan_copilot_entry)
}

pub(crate) fn read_events_file(
    path: &Path,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let f = File::open(path)?;
    let mut evs = Vec::new();
    let mut seg = 0u64;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = v["type"].as_str().unwrap_or("");
        let d = &v["data"];
        match kind {
            "user.message" => {
                let body = non_empty_str(&d["content"])
                    .or_else(|| non_empty_str(&d["text"]))
                    .or_else(|| non_empty_str(&d["prompt"]))
                    .unwrap_or("");
                if !body.is_empty() {
                    evs.push(EventBody::UserMessage {
                        text: body.to_string(),
                        images: vec![],
                        origin: None,
                    });
                }
            }
            "assistant.reasoning" | "assistant.thinking" => {
                let body = non_empty_str(&d["content"])
                    .or_else(|| non_empty_str(&d["text"]))
                    .unwrap_or("");
                if !body.is_empty() {
                    seg += 1;
                    evs.push(EventBody::Thinking {
                        id: format!("ghcp-h-{seg}"),
                        text: body.to_string(),
                    });
                }
            }
            "assistant.message" => {
                if let Some(reason) = non_empty_str(&d["reasoningText"]) {
                    seg += 1;
                    evs.push(EventBody::Thinking {
                        id: format!("ghcp-h-{seg}"),
                        text: reason.to_string(),
                    });
                }
                let body = non_empty_str(&d["content"])
                    .or_else(|| non_empty_str(&d["text"]))
                    .unwrap_or("");
                if !body.is_empty() {
                    seg += 1;
                    evs.push(EventBody::AssistantText {
                        id: format!("ghcp-h-{seg}"),
                        text: body.to_string(),
                    });
                }
            }
            "tool.execution_start" => {
                let cid = non_empty_str(&d["toolCallId"])
                    .or_else(|| non_empty_str(&v["id"]))
                    .unwrap_or("")
                    .to_string();
                let name = non_empty_str(&d["toolName"])
                    .or_else(|| non_empty_str(&d["name"]))
                    .unwrap_or("tool")
                    .to_string();
                let input = d.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let title = non_empty_str(&input["command"])
                    .or_else(|| non_empty_str(&input["path"]))
                    .unwrap_or(&name)
                    .to_string();
                evs.push(EventBody::ToolCall {
                    id: cid,
                    name,
                    title,
                    input,
                    diffs: vec![],
                });
            }
            "tool.execution_complete" => {
                let cid = non_empty_str(&d["toolCallId"])
                    .or_else(|| non_empty_str(&v["id"]))
                    .unwrap_or("")
                    .to_string();
                let is_error = d["success"].as_bool() == Some(false)
                    || d.get("error").is_some_and(|e| !e.is_null());
                let raw_out = non_empty_str(&d["result"]["content"])
                    .or_else(|| non_empty_str(&d["output"]))
                    .or_else(|| non_empty_str(&d["error"]["message"]))
                    .unwrap_or("");
                evs.push(EventBody::ToolResult {
                    id: cid,
                    output: truncate(raw_out, 65536),
                    is_error,
                });
            }
            _ => {}
        }
    }
    let truncated = if let Some(cap) = max_events {
        if evs.len() > cap {
            let skip = evs.len() - cap;
            evs.drain(..skip);
            true
        } else {
            false
        }
    } else {
        false
    };
    Ok((evs, truncated))
}

pub(crate) fn read_limited(
    external_id: &str,
    data_dir: Option<&Path>,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
    let path = find_session_events(external_id, data_dir)
        .ok_or_else(|| session_not_found("GitHub Copilot", external_id))?;
    let size = std::fs::metadata(&path).ok().map(|m| m.len());
    let (evs, truncated) = read_events_file(&path, max_events)?;
    Ok((evs, truncated, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_workspace_yaml_fields() {
        let yaml = r#"
id: 10ffa841-0dc7-4793-815b-bc403bb4444e
cwd: /workspace/demo
git_root: /workspace/demo
branch: feat/test
summary: "Fix auth retry"
updated_at: 2026-12-16T11:22:33Z
repository:
  id: nested-should-not-overwrite
  branch: nested-branch
"#;
        let m = parse_workspace_yaml(yaml);
        assert_eq!(m.id.as_deref(), Some("10ffa841-0dc7-4793-815b-bc403bb4444e"));
        assert_eq!(m.cwd.as_deref(), Some("/workspace/demo"));
        assert_eq!(m.branch.as_deref(), Some("feat/test"));
        assert_eq!(m.summary.as_deref(), Some("Fix auth retry"));
        assert!(m.updated_at.is_some());
    }
}
