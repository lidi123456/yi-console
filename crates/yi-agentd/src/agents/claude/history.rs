//! Claude Code local history scanning, offline reading, and subagent disk log parsing.

use crate::adapters::claude;
use crate::agents::common::projects_jsonl::{read_project_jsonl_limited, scan_project_jsonl_fast};
use crate::history::{
    file_meta_pair, jsonl_files, lookup_cached_path, newest_matching_file, push_tail_event,
    remember_path, scan_indexed_files, subagent_source_label, SubagentDiskLog,
};
use crate::store::CachedHistoryRow;
use crate::util::{now_ms, parse_iso, truncate};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use yi_proto::*;

pub(crate) fn claude_root() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::paths::home().join(".claude"))
        .join("projects")
}

/// All Claude projects directories (host default plus every managed account profile).
pub(crate) fn claude_roots() -> Vec<PathBuf> {
    let mut roots = vec![claude_root()];
    let acct_dir = crate::paths::base_dir().join("accounts").join("claude");
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let p = e.path().join("home").join("projects");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
}

fn claude_files() -> Vec<PathBuf> {
    claude_roots().into_iter().flat_map(|r| jsonl_files(&r)).collect()
}

/// Whether the Claude session log exists (it isn't created if the terminal was opened and closed without saying anything)
pub fn claude_session_exists(id: &str) -> bool {
    find_claude_file(id).is_some()
}

pub(crate) fn find_claude_file(id: &str) -> Option<PathBuf> {
    if let Some(p) = lookup_cached_path(super::ID, id) {
        return Some(p);
    }
    let p = newest_matching_file(
        claude_files()
            .into_iter()
            .filter(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id)),
    )?;
    remember_path(super::ID, id, &p);
    Some(p)
}

pub(crate) fn scan_claude_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, claude_files(), index, since_ms, |p, mt, sz| {
        scan_project_jsonl_fast(&agent, p, mt, sz)
    })
}

pub(crate) fn read_claude_limited(p: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    read_project_jsonl_limited(p, max_events)
}

fn claude_subagent_candidates(task_id: &str) -> [String; 2] {
    if task_id.starts_with("agent-") {
        [format!("{task_id}.jsonl"), format!("agent-{task_id}.jsonl")]
    } else {
        [format!("agent-{task_id}.jsonl"), format!("{task_id}.jsonl")]
    }
}

fn find_claude_subagent_in_projects(projects_dir: &Path, external_id: Option<&str>, task_id: &str) -> Option<PathBuf> {
    if !projects_dir.is_dir() {
        return None;
    }
    let names = claude_subagent_candidates(task_id);
    // 1. Direct lookup under the parent session directory (`<projects>/<slug>/<external_id>/subagents/agent-<task_id>.jsonl`)
    if let Some(ext) = external_id.filter(|s| crate::adapters::is_valid_task_id(s)) {
        if let Ok(slugs) = std::fs::read_dir(projects_dir) {
            for slug in slugs.flatten() {
                let sub_dir = slug.path().join(ext).join("subagents");
                if sub_dir.is_dir() {
                    for name in &names {
                        let cand = sub_dir.join(name);
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
    }
    // 2. Fallback scan across `<projects>/<slug>/*/subagents/agent-<task_id>.jsonl`
    let mut matches = vec![];
    if let Ok(slugs) = std::fs::read_dir(projects_dir) {
        for slug in slugs.flatten() {
            if let Ok(entries) = std::fs::read_dir(slug.path()) {
                for entry in entries.flatten() {
                    let sub_dir = entry.path().join("subagents");
                    if sub_dir.is_dir() {
                        for name in &names {
                            let cand = sub_dir.join(name);
                            if cand.is_file() {
                                matches.push(cand);
                            }
                        }
                    }
                }
            }
        }
    }
    newest_matching_file(matches.into_iter())
}

/// Locate a Claude subagent transcript (`subagents/agent-<task_id>.jsonl`, falling back to a recorded `output_file`).
/// Checks the session's isolated `data_dir` (`CLAUDE_CONFIG_DIR`) before host defaults.
pub fn find_claude_subagent_file(
    data_dir: Option<&Path>,
    external_id: Option<&str>,
    task_id: &str,
    output_file: Option<&str>,
) -> Option<PathBuf> {
    if !crate::adapters::is_valid_task_id(task_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        if let Some(p) = find_claude_subagent_in_projects(&dir.join("projects"), external_id, task_id) {
            return Some(p);
        }
    }
    for root in claude_roots() {
        if let Some(p) = find_claude_subagent_in_projects(&root, external_id, task_id) {
            return Some(p);
        }
    }
    if let Some(out) = output_file.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(out);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn claude_subagent_user_text(v: &Value) -> Option<String> {
    if v["isMeta"].as_bool().unwrap_or(false) {
        return None;
    }
    let c = &v["message"]["content"];
    let text = if let Some(s) = c.as_str() {
        s.to_string()
    } else {
        c.as_array()?
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Parse a Claude subagent JSONL transcript (`agent-<id>.jsonl`, keeping `isSidechain: true` rows).
pub fn read_claude_subagent_log(p: &Path, max_events: usize) -> Result<SubagentDiskLog> {
    let f = File::open(p)?;
    let cap = max_events.clamp(1, 500);
    let mut buf = std::collections::VecDeque::with_capacity(cap.min(256));
    let mut seq = 0i64;
    let mut truncated = false;
    let mut block_n: HashMap<String, u32> = HashMap::new();
    let mut msg_usage: HashMap<String, (u64, u64, u64, u64)> = HashMap::new();
    let mut prompt: Option<String> = None;
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    let mut tool_uses = 0u64;
    let mut last_activity: Option<String> = None;
    let mut last_detail: Option<String> = None;
    let mut open_tools: Vec<(String, String, String)> = Vec::new();
    let mut fallback_ts = file_meta_pair(p).map(|(m, _)| m).unwrap_or_else(now_ms);

    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = v["timestamp"]
            .as_str()
            .and_then(parse_iso)
            .unwrap_or(fallback_ts);
        fallback_ts = ts;
        if started_at.is_none() {
            started_at = Some(ts);
        }
        ended_at = Some(ts);

        match v["type"].as_str() {
            Some("user") => {
                let mut had_tool_result = false;
                for ev in claude::user_content_events(&v["message"]["content"]) {
                    if let EventBody::ToolResult { id, .. } = &ev {
                        had_tool_result = true;
                        open_tools.retain(|(oid, _, _)| oid != id);
                        push_tail_event(&mut buf, &mut seq, ts, ev, cap, &mut truncated);
                    }
                }
                if !had_tool_result {
                    if let Some(t) = claude_subagent_user_text(&v) {
                        if prompt.is_none() {
                            prompt = Some(truncate(&t, 16 * 1024));
                        } else {
                            push_tail_event(
                                &mut buf,
                                &mut seq,
                                ts,
                                EventBody::UserMessage { text: t, images: vec![], origin: None },
                                cap,
                                &mut truncated,
                            );
                        }
                    }
                }
            }
            Some("assistant") => {
                let msg = &v["message"];
                let mid = msg["id"]
                    .as_str()
                    .or(v["uuid"].as_str())
                    .unwrap_or("")
                    .to_string();
                let u = &msg["usage"];
                if u.is_object() {
                    let key = if mid.is_empty() { format!("anon-{seq}") } else { mid.clone() };
                    let e = msg_usage.entry(key).or_insert((0, 0, 0, 0));
                    e.0 = e.0.max(u["input_tokens"].as_u64().unwrap_or(0));
                    e.1 = e.1.max(u["output_tokens"].as_u64().unwrap_or(0));
                    e.2 = e.2.max(u["cache_read_input_tokens"].as_u64().unwrap_or(0));
                    e.3 = e.3.max(u["cache_creation_input_tokens"].as_u64().unwrap_or(0));
                }
                for b in msg["content"].as_array().into_iter().flatten() {
                    let c = block_n.entry(mid.clone()).or_insert(0);
                    *c += 1;
                    for ev in claude::blocks_to_events(b, &format!("{mid}:{c}")) {
                        if let EventBody::ToolCall { id, name, title, .. } = &ev {
                            tool_uses += 1;
                            last_activity = Some(name.clone());
                            last_detail = (!title.is_empty()).then(|| truncate(title, 120));
                            open_tools.push((id.clone(), name.clone(), title.clone()));
                        }
                        push_tail_event(&mut buf, &mut seq, ts, ev, cap, &mut truncated);
                    }
                }
            }
            _ => {}
        }
    }

    let (activity, activity_detail) = if let Some((_, name, title)) = open_tools.last() {
        (Some(name.clone()), (!title.is_empty()).then(|| truncate(title, 120)))
    } else {
        (last_activity, last_detail)
    };
    let tokens_sum: u64 = msg_usage
        .values()
        .map(|(i, o, cr, cw)| i.saturating_add(*o).saturating_add(*cr).saturating_add(*cw))
        .sum();
    Ok(SubagentDiskLog {
        events: buf.into_iter().collect(),
        prompt,
        started_at,
        ended_at,
        tool_uses,
        total_tokens: (tokens_sum > 0).then_some(tokens_sum),
        activity,
        activity_detail,
        truncated,
        source: subagent_source_label(p),
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_subagent_file_discovery_and_read() {
        let base = std::env::temp_dir().join(format!("yi-sub-claude-{}", uuid::Uuid::new_v4()));
        let sub_dir = base.join("projects").join("demo-proj").join("ext-1").join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let f = sub_dir.join("agent-a90b123.jsonl");
        std::fs::write(
            &f,
            concat!(
                r#"{"type":"user","isSidechain":true,"timestamp":"2026-12-08T01:00:00Z","message":{"role":"user","content":"Audit the 3D exporter"}}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-08T01:00:05Z","message":{"id":"m1","usage":{"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":300,"cache_creation_input_tokens":0},"content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"pytest tests/test_3d.py"}}]}}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-08T01:00:06Z","message":{"id":"m1","usage":{"input_tokens":1000,"output_tokens":250,"cache_read_input_tokens":300,"cache_creation_input_tokens":0},"content":[{"type":"text","text":"Running tests now."}]}}"#, "\n",
                r#"{"type":"user","isSidechain":true,"timestamp":"2026-12-08T01:00:10Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"2 passed"}]}}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-08T01:00:12Z","message":{"id":"m2","usage":{"input_tokens":500,"output_tokens":100},"content":[{"type":"tool_use","id":"tu2","name":"Read","input":{"file_path":"src/export.py"}}]}}"#, "\n",
            ),
        )
        .unwrap();

        assert!(find_claude_subagent_file(Some(&base), Some("ext-1"), "../evil", None).is_none());
        let found = find_claude_subagent_file(Some(&base), Some("ext-1"), "a90b123", None);
        assert_eq!(found.as_deref(), Some(f.as_path()));

        let log = read_claude_subagent_log(&f, 50).unwrap();
        assert_eq!(log.prompt.as_deref(), Some("Audit the 3D exporter"));
        assert_eq!(log.tool_uses, 2);
        // m1 deduplicated: 1000+250+300 = 1550; m2: 500+100 = 600; total = 2150
        assert_eq!(log.total_tokens, Some(2150));
        assert_eq!(log.activity.as_deref(), Some("Read"));
        assert_eq!(log.activity_detail.as_deref(), Some("src/export.py"));
        assert!(!log.truncated);
        assert_eq!(log.events.len(), 4);

        let capped = read_claude_subagent_log(&f, 2).unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.events.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }
}
