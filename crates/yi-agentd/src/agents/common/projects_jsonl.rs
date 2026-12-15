//! Format-level scanner and offline reader for project-directory message JSONL logs
//! (`<root>/<project>/<id>.jsonl` with `{"type":"user"|"assistant"|"ai-title","message":{...}}`).
//!
//! Shared across agents that persist sessions in this format without creating horizontal
//! imports between concrete agent modules.

use crate::adapters::summarize_input;
use crate::history::{
    read_tail_lines_window, HEAD_FALLBACK_BUDGET, HEAD_SCAN_BUDGET, SMALL_FILE_THRESHOLD,
    TAIL_SCAN_WINDOWS,
};
use crate::util::{parse_iso, truncate};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use yi_proto::{AgentId, EventBody, FileDiff, HistoryEntry, PlanEntry};

/// Text the user actually typed (excluding command echoes and system-injected `<...>` blocks).
pub(crate) fn project_user_text(v: &Value) -> Option<String> {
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
    if t.is_empty() || t.starts_with('<') {
        return None;
    }
    Some(t.to_string())
}

fn tool_result_text(c: &Value) -> String {
    let s = if let Some(s) = c.as_str() {
        s.to_string()
    } else {
        c.as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    truncate(&s, 64 * 1024)
}

fn tool_diffs(name: &str, input: &Value) -> Vec<FileDiff> {
    let path = input["file_path"].as_str().unwrap_or("").to_string();
    let s = |v: &Value| v.as_str().map(str::to_string);
    match name {
        "Edit" => vec![FileDiff {
            path,
            old_text: s(&input["old_string"]),
            new_text: s(&input["new_string"]),
            unified: None,
        }],
        "MultiEdit" => input["edits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| FileDiff {
                path: path.clone(),
                old_text: s(&e["old_string"]),
                new_text: s(&e["new_string"]),
                unified: None,
            })
            .collect(),
        "Write" => vec![FileDiff {
            path,
            old_text: None,
            new_text: s(&input["content"]),
            unified: None,
        }],
        _ => vec![],
    }
}

/// Blank or only zero-width characters (models occasionally emit a long run, which shows as an empty message).
pub(crate) fn is_blank(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_whitespace() || matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}'))
}

fn blocks_to_events(block: &Value, bid: &str) -> Vec<EventBody> {
    match block["type"].as_str().unwrap_or("") {
        "text" => {
            let text = block["text"].as_str().unwrap_or("").to_string();
            if is_blank(&text) {
                vec![]
            } else {
                vec![EventBody::AssistantText {
                    id: bid.to_string(),
                    text,
                }]
            }
        }
        "thinking" => {
            let text = block["thinking"].as_str().unwrap_or("").to_string();
            if is_blank(&text) {
                vec![]
            } else {
                vec![EventBody::Thinking {
                    id: bid.to_string(),
                    text,
                }]
            }
        }
        "tool_use" => {
            let name = block["name"].as_str().unwrap_or("tool").to_string();
            let input = block["input"].clone();
            let id = block["id"].as_str().unwrap_or(bid).to_string();
            let mut evs = vec![EventBody::ToolCall {
                id,
                title: summarize_input(&name, &input),
                diffs: tool_diffs(&name, &input),
                name: name.clone(),
                input: input.clone(),
            }];
            if name == "TodoWrite" {
                let entries = input["todos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| PlanEntry {
                        content: t["content"].as_str().unwrap_or("").to_string(),
                        status: t["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect();
                evs.push(EventBody::Plan {
                    entries,
                    session_scoped: false,
                });
            }
            evs
        }
        _ => vec![],
    }
}

fn user_tool_result_events(content: &Value) -> Vec<EventBody> {
    let mut out = vec![];
    for b in content.as_array().into_iter().flatten() {
        if b["type"].as_str() == Some("tool_result") {
            out.push(EventBody::ToolResult {
                id: b["tool_use_id"].as_str().unwrap_or("").to_string(),
                output: tool_result_text(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            });
        }
    }
    out
}

/// Fast Head+Tail scanner for project-directory JSONL transcripts.
pub(crate) fn scan_project_jsonl_fast(
    agent: &AgentId,
    p: &Path,
    mtime: i64,
    size: u64,
) -> Option<HistoryEntry> {
    let mut f = File::open(p).ok()?;
    let id = p.file_stem()?.to_str()?.to_string();
    let mut cwd = String::new();
    let mut first_user: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut count = 0u64;
    let mut last_ts = 0i64;
    let small = size <= SMALL_FILE_THRESHOLD;

    let mut bytes_read = 0u64;
    for line in BufReader::new(&f).lines().map_while(Result::ok) {
        bytes_read += line.len() as u64 + 1;
        let is_msg = line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"");
        let is_title = line.contains("\"type\":\"ai-title\"");
        if is_msg || is_title {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                match v["type"].as_str() {
                    Some("ai-title") => ai_title = v["aiTitle"].as_str().map(str::to_string),
                    Some("user") | Some("assistant") => {
                        if !v["isSidechain"].as_bool().unwrap_or(false) {
                            if cwd.is_empty() {
                                cwd = v["cwd"].as_str().unwrap_or("").to_string();
                            }
                            if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                                last_ts = last_ts.max(ts);
                            }
                            if v["type"] == "user" {
                                if let Some(t) = project_user_text(&v) {
                                    count += 1;
                                    if first_user.is_none() {
                                        first_user = Some(t);
                                    }
                                }
                            } else {
                                count += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !small {
            let have_head = !cwd.is_empty() && first_user.is_some();
            let budget = if first_user.is_some() {
                HEAD_SCAN_BUDGET
            } else {
                HEAD_FALLBACK_BUDGET
            };
            if (have_head && bytes_read >= 64 * 1024) || bytes_read >= budget {
                break;
            }
        }
    }

    if !small {
        let mut saw_tail_ts = false;
        for &win in TAIL_SCAN_WINDOWS {
            for line in read_tail_lines_window(&mut f, size, win) {
                let is_msg = line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"");
                let is_title = line.contains("\"type\":\"ai-title\"");
                if !is_msg && !is_title {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match v["type"].as_str() {
                    Some("ai-title") => ai_title = v["aiTitle"].as_str().map(str::to_string),
                    Some("user") | Some("assistant") => {
                        if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                            last_ts = last_ts.max(ts);
                            saw_tail_ts = true;
                        }
                    }
                    _ => {}
                }
            }
            if saw_tail_ts || size <= win {
                break;
            }
        }
        if !saw_tail_ts {
            last_ts = last_ts.max(mtime);
        }
    }

    if count == 0 && first_user.is_none() {
        return None;
    }
    Some(HistoryEntry {
        agent: Some(agent.clone()),
        tool: agent.legacy_tool_fallback(),
        id,
        cwd,
        title: truncate(&ai_title.or(first_user).unwrap_or_default(), 100),
        updated_at: if last_ts > 0 { last_ts } else { mtime },
        message_count: small.then_some(count),
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: false,
    })
}

/// Offline full/capped event reader for project-directory message JSONL transcripts.
pub(crate) fn read_project_jsonl_limited(
    p: &Path,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let f = File::open(p)?;
    let mut out = vec![];
    let mut n: HashMap<String, u32> = HashMap::new();
    let mut truncated = false;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if max_events.is_some_and(|cap| out.len() >= cap) {
            truncated = true;
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["isSidechain"].as_bool().unwrap_or(false) {
            continue;
        }
        match v["type"].as_str() {
            Some("user") => {
                if let Some(t) = project_user_text(&v) {
                    out.push(EventBody::UserMessage {
                        text: t,
                        images: vec![],
                        origin: None,
                    });
                } else {
                    out.extend(user_tool_result_events(&v["message"]["content"]));
                }
            }
            Some("assistant") => {
                let mid = v["message"]["id"]
                    .as_str()
                    .or(v["uuid"].as_str())
                    .unwrap_or("")
                    .to_string();
                for b in v["message"]["content"].as_array().into_iter().flatten() {
                    let c = n.entry(mid.clone()).or_insert(0);
                    *c += 1;
                    out.extend(blocks_to_events(b, &format!("{mid}:{c}")));
                }
            }
            _ => {}
        }
    }
    if let Some(cap) = max_events {
        if out.len() > cap {
            out.truncate(cap);
            truncated = true;
        }
    }
    Ok((out, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn project_jsonl_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("abc.jsonl");
        let mut f = File::create(&p).unwrap();
        writeln!(f, r#"{{"type":"user","isMeta":true,"message":{{"role":"user","content":"<x>"}},"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"role":"user","content":"fix a bug"}},"cwd":"/w","timestamp":"2026-01-01T00:00:01Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"assistant","message":{{"id":"m1","content":[{{"type":"text","text":"ok"}},{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"ls"}}}}]}},"cwd":"/w","timestamp":"2026-01-01T00:00:02Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":"a.txt"}}]}},"cwd":"/w","timestamp":"2026-01-01T00:00:03Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"ai-title","aiTitle":"Fix issue"}}"#).unwrap();
        drop(f);
        let sz = std::fs::metadata(&p).unwrap().len();
        let aid = AgentId::builtin("sample-agent");
        let e = scan_project_jsonl_fast(&aid, &p, 0, sz).unwrap();
        assert_eq!(e.title, "Fix issue");
        assert_eq!(e.cwd, "/w");
        assert_eq!(e.agent_id().unwrap().as_str(), "sample-agent");
        let (evs, truncated) = read_project_jsonl_limited(&p, None).unwrap();
        assert!(!truncated);
        assert!(matches!(&evs[0], EventBody::UserMessage { text, .. } if text == "fix a bug"));
        assert!(matches!(&evs[1], EventBody::AssistantText { .. }));
        assert!(matches!(&evs[2], EventBody::ToolCall { name, .. } if name == "Bash"));
        assert!(matches!(&evs[3], EventBody::ToolResult { output, .. } if output == "a.txt"));

        let (capped, was_trunc) = read_project_jsonl_limited(&p, Some(2)).unwrap();
        assert!(was_trunc);
        assert_eq!(capped.len(), 2);
    }

    #[test]
    fn progressive_tail_scan_handles_oversized_last_line_and_mtime_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let aid = AgentId::builtin("sample-agent");
        let p_mid = dir.path().join("tail-90k.jsonl");
        let mut f_mid = File::create(&p_mid).unwrap();
        writeln!(
            f_mid,
            r#"{{"type":"user","cwd":"/repo/a","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"head msg"}}}}"#
        )
        .unwrap();
        let pad_20k = "p".repeat(20_000);
        for _ in 0..15 {
            writeln!(
                f_mid,
                r#"{{"type":"assistant","timestamp":"2026-01-01T00:01:00Z","message":{{"id":"m","content":[{{"type":"text","text":"{pad_20k}"}}]}}}}"#
            )
            .unwrap();
        }
        let big_tail_pad = "z".repeat(90_000);
        writeln!(
            f_mid,
            r#"{{"type":"assistant","timestamp":"2026-05-10T08:00:00Z","message":{{"id":"m_last","content":[{{"type":"text","text":"{big_tail_pad}"}}]}}}}"#
        )
        .unwrap();
        drop(f_mid);
        let sz_mid = std::fs::metadata(&p_mid).unwrap().len();
        let e_mid = scan_project_jsonl_fast(&aid, &p_mid, 100, sz_mid).unwrap();
        assert_eq!(e_mid.updated_at, parse_iso("2026-05-10T08:00:00Z").unwrap());

        let p_huge = dir.path().join("tail-1200k.jsonl");
        let mut f_huge = File::create(&p_huge).unwrap();
        writeln!(
            f_huge,
            r#"{{"type":"user","cwd":"/repo/b","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"old head"}}}}"#
        )
        .unwrap();
        let huge_tail = "h".repeat(1_200_000);
        writeln!(
            f_huge,
            r#"{{"type":"assistant","timestamp":"2026-05-15T09:00:00Z","message":{{"id":"m_huge","content":[{{"type":"text","text":"{huge_tail}"}}]}}}}"#
        )
        .unwrap();
        drop(f_huge);
        let sz_huge = std::fs::metadata(&p_huge).unwrap().len();
        let mtime = parse_iso("2026-05-20T00:00:00Z").unwrap();
        let e_huge = scan_project_jsonl_fast(&aid, &p_huge, mtime, sz_huge).unwrap();
        assert_eq!(e_huge.updated_at, mtime);
    }

    #[test]
    fn blocks_to_events_drops_zero_width_blank_blocks() {
        let zw_text = serde_json::json!({
            "type": "text",
            "text": " \u{200b}\u{200c}\u{200d}\u{2060}\u{feff}\n"
        });
        assert!(blocks_to_events(&zw_text, "b1").is_empty());

        let zw_think = serde_json::json!({
            "type": "thinking",
            "thinking": "\u{200b}\u{feff}"
        });
        assert!(blocks_to_events(&zw_think, "b2").is_empty());

        let real_text = serde_json::json!({
            "type": "text",
            "text": "\u{200b}hello"
        });
        assert_eq!(blocks_to_events(&real_text, "b3").len(), 1);
    }
}
