//! Pi local tree-JSONL history scanning and offline reading.

use crate::history::{
    lookup_cached_path, remember_path, scan_indexed_files,
};
use crate::store::CachedHistoryRow;
use crate::util::{parse_iso, truncate};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use yi_proto::*;

pub(crate) fn pi_sessions_root() -> PathBuf {
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_SESSION_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("sessions");
        }
    }
    crate::paths::home().join(".pi").join("agent").join("sessions")
}

fn collect_pi_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(p);
        } else if p.is_dir() {
            if let Ok(sub) = std::fs::read_dir(&p) {
                for s in sub.flatten() {
                    let sp = s.path();
                    if sp.is_file() && sp.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        out.push(sp);
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn find_pi_file(id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    if let Some(p) = lookup_cached_path(super::ID, id) {
        return Some(p);
    }
    let suffix = format!("_{id}.jsonl");
    let exact = format!("{id}.jsonl");
    for p in collect_pi_files(&pi_sessions_root()) {
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if fname == exact || fname.ends_with(&suffix) {
            remember_path(super::ID, id, &p);
            return Some(p);
        }
    }
    None
}

pub(crate) fn scan_pi_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let files = collect_pi_files(&pi_sessions_root());
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, files, index, since_ms, scan_pi_file)
}

fn pi_user_text(msg: &Value) -> String {
    let content = &msg["content"];
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| (b["type"].as_str() == Some("text")).then(|| b["text"].as_str()).flatten())
        .collect::<Vec<_>>()
        .join("\n")
}

fn scan_pi_file(path: &Path, mtime_ms: i64, size: u64) -> Option<HistoryEntry> {
    let f = File::open(path).ok()?;
    let reader = BufReader::new(f);
    let mut id = String::new();
    let mut cwd = String::new();
    let mut updated_at = mtime_ms;
    let mut custom_name = String::new();
    let mut first_user = String::new();
    let mut msg_count = 0u32;

    for (idx, line) in reader.lines().enumerate() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
            updated_at = updated_at.max(ts);
        }
        match v["type"].as_str().unwrap_or("") {
            "session" if idx == 0 || id.is_empty() => {
                if let Some(s) = v["id"].as_str() {
                    id = s.to_string();
                }
                if let Some(c) = v["cwd"].as_str() {
                    cwd = c.to_string();
                }
            }
            "session_info" => {
                if let Some(n) = v["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    custom_name = n.to_string();
                }
            }
            "message" => {
                let msg = &v["message"];
                if msg["role"].as_str() == Some("user") {
                    msg_count = msg_count.saturating_add(1);
                    if first_user.is_empty() {
                        let txt = pi_user_text(msg);
                        let clean = txt.trim();
                        if !clean.is_empty() {
                            first_user = truncate(clean.lines().next().unwrap_or(clean), 120);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if id.is_empty() {
        return None;
    }
    let title = if !custom_name.is_empty() {
        custom_name
    } else {
        first_user
    };
    Some(HistoryEntry {
        agent: Some(AgentId::builtin(super::ID)),
        tool: ToolKind::Pi,
        id,
        cwd,
        title,
        updated_at,
        message_count: Some(msg_count as u64),
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: msg_count == 0,
    })
}

pub(crate) fn read_pi_limited(path: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    let text = std::fs::read_to_string(path)?;
    let mut entries: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut last_tree_idx: Option<usize> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if v["type"].as_str() == Some("session") {
            continue;
        }
        let idx = entries.len();
        if let Some(eid) = v["id"].as_str().filter(|s| !s.is_empty()) {
            by_id.insert(eid.to_string(), idx);
            last_tree_idx = Some(idx);
        }
        entries.push(v);
    }

    // Trace active branch from the latest leaf entry back to root; fall back to linear order for v1 files.
    let ordered: Vec<&Value> = if let Some(mut cur_idx) = last_tree_idx {
        let mut chain = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while seen.insert(cur_idx) {
            let entry = &entries[cur_idx];
            chain.push(entry);
            let Some(pid) = entry["parentId"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            let Some(&pidx) = by_id.get(pid) else {
                break;
            };
            cur_idx = pidx;
        }
        chain.reverse();
        chain
    } else {
        entries.iter().collect()
    };

    let mut evs: Vec<EventBody> = Vec::new();
    let mut call_idx: HashMap<String, usize> = HashMap::new();
    let mut seg_n = 0u64;

    for entry in ordered {
        match entry["type"].as_str().unwrap_or("") {
            "message" => {
                let msg = &entry["message"];
                match msg["role"].as_str().unwrap_or("") {
                    "user" => {
                        let txt = pi_user_text(msg);
                        if !txt.trim().is_empty() {
                            evs.push(EventBody::UserMessage {
                                text: txt,
                                images: vec![],
                                origin: None,
                            });
                        }
                    }
                    "assistant" => {
                        for block in msg["content"].as_array().into_iter().flatten() {
                            match block["type"].as_str().unwrap_or("") {
                                "thinking" => {
                                    if let Some(t) = block["thinking"].as_str().filter(|s| !s.trim().is_empty()) {
                                        seg_n += 1;
                                        evs.push(EventBody::Thinking {
                                            id: format!("pi-h-{seg_n}"),
                                            text: t.to_string(),
                                        });
                                    }
                                }
                                "text" => {
                                    if let Some(t) = block["text"].as_str().filter(|s| !s.trim().is_empty()) {
                                        seg_n += 1;
                                        evs.push(EventBody::AssistantText {
                                            id: format!("pi-h-{seg_n}"),
                                            text: t.to_string(),
                                        });
                                    }
                                }
                                "toolCall" => {
                                    let cid = block["id"].as_str().unwrap_or("").to_string();
                                    let name = block["name"].as_str().unwrap_or("tool").to_string();
                                    let input = block["arguments"].clone();
                                    let title = input["command"]
                                        .as_str()
                                        .or_else(|| input["path"].as_str())
                                        .unwrap_or(&name)
                                        .to_string();
                                    if !cid.is_empty() {
                                        call_idx.insert(cid.clone(), evs.len());
                                    }
                                    evs.push(EventBody::ToolCall {
                                        id: cid,
                                        name,
                                        title,
                                        input,
                                        diffs: vec![],
                                    });
                                }
                                _ => {}
                            }
                        }
                        if let Some(usage) = crate::adapters::pi::parse_usage(&msg["usage"]) {
                            evs.push(EventBody::Usage { usage });
                        }
                    }
                    "toolResult" => {
                        let cid = msg["toolCallId"].as_str().unwrap_or("").to_string();
                        let output = crate::adapters::pi::extract_content_text(&msg["content"]);
                        let is_error = msg["isError"].as_bool().unwrap_or(false);
                        if let Some(diff) = msg["details"]["diff"].as_str().filter(|d| !d.is_empty()) {
                            if let Some(&idx) = call_idx.get(&cid) {
                                if let Some(EventBody::ToolCall { input, diffs, .. }) = evs.get_mut(idx) {
                                    let path = input["path"]
                                        .as_str()
                                        .or_else(|| input["file_path"].as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    diffs.push(FileDiff {
                                        path,
                                        old_text: None,
                                        new_text: None,
                                        unified: Some(diff.to_string()),
                                    });
                                }
                            }
                        }
                        evs.push(EventBody::ToolResult {
                            id: cid,
                            output: truncate(&output, 64 * 1024),
                            is_error,
                        });
                    }
                    _ => {}
                }
            }
            "compaction" => {
                evs.push(EventBody::Compact {
                    phase: "done".into(),
                    trigger: Some("auto".into()),
                    pre_tokens: entry["tokensBefore"].as_u64(),
                    post_tokens: None,
                    duration_ms: None,
                });
            }
            _ => {}
        }
    }

    if let Some(limit) = max_events {
        if evs.len() > limit {
            let drop_n = evs.len() - limit;
            evs.drain(0..drop_n);
            return Ok((evs, true));
        }
    }
    Ok((evs, false))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_tree_history_scan_and_read() {
        let dir = std::env::temp_dir().join(format!("yi-pi-hist-{}", uuid::Uuid::new_v4()));
        let sub = dir.join("--tmp-repo--");
        std::fs::create_dir_all(&sub).unwrap();
        let path = sub.join("2026-12-11T07-00-00-000Z_pi-sess-1.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":3,"id":"pi-sess-1","timestamp":"2026-12-11T07:00:00.000Z","cwd":"/tmp/repo"}"#, "\n",
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-11T07:00:01.000Z","message":{"role":"user","content":"Fix bug","timestamp":1796972401000}}"#, "\n",
                r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-11T07:00:02.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspecting"},{"type":"toolCall","id":"tc1","name":"edit","arguments":{"path":"a.rs"}}],"provider":"openai","model":"gpt-6.2-sol","usage":{"input":100,"output":20,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.001}},"stopReason":"toolUse","timestamp":1796972402000}}"#, "\n",
                r#"{"type":"message","id":"m_abandoned","parentId":"m1","timestamp":"2026-12-11T07:00:02.500Z","message":{"role":"assistant","content":[{"type":"text","text":"Abandoned branch"}],"provider":"openai","model":"gpt-6.2-sol","stopReason":"stop","timestamp":1796972402500}}"#, "\n",
                r#"{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-11T07:00:03.000Z","message":{"role":"toolResult","toolCallId":"tc1","toolName":"edit","content":[{"type":"text","text":"ok"}],"details":{"diff":"--- a.rs\n+++ a.rs\n@@ -1 +1 @@\n-a\n+b\n"},"isError":false,"timestamp":1796972403000}}"#, "\n",
                r#"{"type":"message","id":"m4","parentId":"m3","timestamp":"2026-12-11T07:00:04.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Fixed!"}],"provider":"openai","model":"gpt-6.2-sol","stopReason":"stop","timestamp":1796972404000}}"#, "\n",
                r#"{"type":"session_info","id":"s1","parentId":"m4","timestamp":"2026-12-11T07:00:05.000Z","name":"Bug fix session"}"#, "\n",
            ),
        )
        .unwrap();

        let entry = scan_pi_file(&path, 1796972405000, 1000).unwrap();
        assert_eq!(entry.id, "pi-sess-1");
        assert_eq!(entry.cwd, "/tmp/repo");
        assert_eq!(entry.title, "Bug fix session");
        assert_eq!(entry.message_count, Some(1));

        let (evs, truncated) = read_pi_limited(&path, None).unwrap();
        assert!(!truncated);
        assert!(!evs.iter().any(|e| matches!(e, EventBody::AssistantText { text, .. } if text == "Abandoned branch")));
        assert!(evs.iter().any(|e| matches!(e, EventBody::UserMessage { text, .. } if text == "Fix bug")));
        assert!(evs.iter().any(|e| matches!(e, EventBody::Thinking { text, .. } if text == "Inspecting")));
        assert!(evs.iter().any(|e| matches!(e, EventBody::ToolCall { id, diffs, .. } if id == "tc1" && !diffs.is_empty())));
        assert!(evs.iter().any(|e| matches!(e, EventBody::ToolResult { id, is_error: false, .. } if id == "tc1")));
        assert!(evs.iter().any(|e| matches!(e, EventBody::AssistantText { text, .. } if text == "Fixed!")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
