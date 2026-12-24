//! Amp CLI cloud thread history listing (`amp threads list --json`) and export reading
//! (`amp threads export -- <id>`). Every CLI call uses `Stdio::null()` stdin so unauthenticated
//! Amp exits immediately without blocking on interactive login prompts.

use crate::agents::common::non_empty_str;
use crate::util::{parse_iso, truncate};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use yi_proto::*;

/// Strict Amp thread ID validator: rejects leading `-`, whitespace, control chars, path
/// separators, and any non-`[A-Za-z0-9_-]` characters to prevent Commander.js option injection.
pub(crate) fn is_valid_amp_thread_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_ts_ms(v: &Value) -> i64 {
    if let Some(n) = v.as_i64() {
        return if n > 0 && n < 10_000_000_000 {
            n * 1000
        } else {
            n
        };
    }
    if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
        let n = f as i64;
        return if n < 10_000_000_000 { n * 1000 } else { n };
    }
    v.as_str().and_then(parse_iso).unwrap_or(0)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse Amp's `tree` field (usually a `file://` URI such as `file:///repo/app` or
/// `file:///C:/Users/me/proj`) into a local filesystem path.
pub(crate) fn parse_tree_uri(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some(rest) = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("FILE://"))
    else {
        return trimmed.to_string();
    };
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode(rest);
    // Normalize Windows file URI paths like `/C:/Users/foo` -> `C:/Users/foo`.
    let b = decoded.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        decoded[1..].to_string()
    } else {
        decoded
    }
}

pub(crate) fn parse_threads_list_json(raw: &str, since_ms: Option<i64>) -> Vec<HistoryEntry> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return vec![];
    };
    let arr = val
        .as_array()
        .or_else(|| val["threads"].as_array())
        .or_else(|| val["data"].as_array());
    let Some(items) = arr else {
        return vec![];
    };
    let since = since_ms.unwrap_or(0);
    let agent = AgentId::builtin(super::ID);
    let tool = agent.legacy_tool_fallback();
    let mut out = Vec::new();
    for item in items {
        let Some(id) = non_empty_str(&item["id"])
            .or_else(|| non_empty_str(&item["threadId"]))
            .filter(|s| is_valid_amp_thread_id(s))
        else {
            continue;
        };
        let updated_at = parse_ts_ms(&item["updated"])
            .max(parse_ts_ms(&item["updatedAt"]))
            .max(parse_ts_ms(&item["lastModified"]))
            .max(parse_ts_ms(&item["createdAt"]))
            .max(parse_ts_ms(&item["created"]));
        if updated_at > 0 && updated_at < since {
            continue;
        }
        let title = non_empty_str(&item["title"])
            .or_else(|| non_empty_str(&item["name"]))
            .unwrap_or("")
            .to_string();
        let cwd = non_empty_str(&item["tree"])
            .map(parse_tree_uri)
            .or_else(|| non_empty_str(&item["cwd"]).map(str::to_string))
            .or_else(|| non_empty_str(&item["directory"]).map(str::to_string))
            .or_else(|| non_empty_str(&item["workspacePath"]).map(str::to_string))
            .unwrap_or_default();
        let message_count = item["messageCount"]
            .as_u64()
            .or_else(|| item["messages"].as_array().map(|a| a.len() as u64));
        out.push(HistoryEntry {
            agent: Some(agent.clone()),
            tool,
            id: id.to_string(),
            cwd,
            title: truncate(&title, 100),
            updated_at,
            message_count,
            readable: true,
            imported_session_id: None,
            project_root: None,
            branch: None,
            file_size: None,
            noise: false,
        });
    }
    out
}

fn extract_amp_tool_result(b: &Value) -> (String, bool) {
    // Amp `threads export` wraps tool results inside `b["run"]` (`{status, result/output/error}`),
    // while stream-json / Claude-compat uses top-level `b["content"]` + `b["is_error"]`.
    if let Some(run) = b.get("run").filter(|v| v.is_object()) {
        let status = run["status"].as_str().unwrap_or("");
        let is_error = matches!(
            status,
            "error" | "failed" | "rejected-by-user" | "cancelled" | "canceled"
        ) || run["isError"].as_bool().unwrap_or(false)
            || run["is_error"].as_bool().unwrap_or(false);
        let raw_output = if !run["result"].is_null() {
            super::adapter::flatten_tool_result_content(&run["result"])
        } else if !run["output"].is_null() {
            super::adapter::flatten_tool_result_content(&run["output"])
        } else if !run["error"].is_null() {
            run["error"]["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| super::adapter::flatten_tool_result_content(&run["error"]))
        } else if !run["reason"].is_null() {
            super::adapter::flatten_tool_result_content(&run["reason"])
        } else if !b["content"].is_null() {
            super::adapter::flatten_tool_result_content(&b["content"])
        } else {
            String::new()
        };
        return (truncate(&raw_output, 65_536), is_error);
    }
    let output = super::adapter::flatten_tool_result_content(&b["content"]);
    let is_error = b["is_error"].as_bool().unwrap_or(false)
        || b["isError"].as_bool().unwrap_or(false);
    (truncate(&output, 65_536), is_error)
}

pub(crate) fn parse_thread_export_json(
    raw: &str,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let val: Value = serde_json::from_str(raw)?;
    let messages = val["messages"]
        .as_array()
        .or_else(|| val["thread"]["messages"].as_array())
        .or_else(|| val.as_array());
    let Some(msgs) = messages else {
        return Ok((vec![], false));
    };
    let mut evs = Vec::new();
    let mut seq = 0u64;

    for msg in msgs {
        let role = msg["role"].as_str().unwrap_or("");
        if let Some(s) = msg["content"].as_str().filter(|s| !s.trim().is_empty()) {
            match role {
                "user" => evs.push(EventBody::UserMessage {
                    text: s.to_string(),
                    images: vec![],
                    origin: None,
                }),
                "assistant" => {
                    seq += 1;
                    evs.push(EventBody::AssistantText {
                        id: format!("amp-h-{seq}"),
                        text: s.to_string(),
                    });
                }
                _ => {}
            }
            continue;
        }
        if let Some(blocks) = msg["content"].as_array() {
            let mut user_text = Vec::new();
            for b in blocks {
                match b["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = b["text"].as_str().filter(|s| !s.trim().is_empty()) {
                            if role == "user" {
                                user_text.push(t.to_string());
                            } else {
                                seq += 1;
                                evs.push(EventBody::AssistantText {
                                    id: format!("amp-h-{seq}"),
                                    text: t.to_string(),
                                });
                            }
                        }
                    }
                    "thinking" => {
                        if let Some(t) = b["thinking"]
                            .as_str()
                            .or_else(|| b["text"].as_str())
                            .filter(|s| !s.trim().is_empty())
                        {
                            seq += 1;
                            evs.push(EventBody::Thinking {
                                id: format!("amp-h-{seq}"),
                                text: t.to_string(),
                            });
                        }
                    }
                    "tool_use" => {
                        seq += 1;
                        let cid = non_empty_str(&b["id"])
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("amp-tc-{seq}"));
                        let name = super::adapter::normalize_tool_name(
                            b["name"].as_str().unwrap_or("tool"),
                        );
                        let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                        let title = crate::adapters::summarize_input(&name, &input);
                        evs.push(EventBody::ToolCall {
                            id: cid,
                            name,
                            title,
                            input,
                            diffs: vec![],
                        });
                    }
                    "tool_result" => {
                        let cid = non_empty_str(&b["toolUseID"])
                            .or_else(|| non_empty_str(&b["tool_use_id"]))
                            .unwrap_or("")
                            .to_string();
                        if !cid.is_empty() {
                            let (output, is_error) = extract_amp_tool_result(b);
                            evs.push(EventBody::ToolResult {
                                id: cid,
                                output,
                                is_error,
                            });
                        }
                    }
                    _ => {}
                }
            }
            if !user_text.is_empty() {
                evs.push(EventBody::UserMessage {
                    text: user_text.join("\n"),
                    images: vec![],
                    origin: None,
                });
            }
        }
    }

    let mut truncated = false;
    if let Some(cap) = max_events {
        if evs.len() > cap {
            let drop_n = evs.len() - cap;
            evs.drain(..drop_n);
            truncated = true;
        }
    }
    Ok((evs, truncated))
}

pub(crate) async fn list_threads(
    program: &Path,
    env: &BTreeMap<String, String>,
    env_unset: &[String],
    since_ms: Option<i64>,
) -> Vec<HistoryEntry> {
    let args = vec![
        "threads".to_string(),
        "list".to_string(),
        "--json".to_string(),
        "--limit".to_string(),
        "100".to_string(),
    ];
    let mut cmd: tokio::process::Command = crate::adapters::std_command(program, &args).into();
    crate::proctree::prepare(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for k in env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let Ok(child) = crate::proctree::spawn(cmd) else {
        return vec![];
    };
    let _tree = crate::proctree::Tree::attach(&child);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output()).await
    else {
        return vec![];
    };
    if !out.status.success() {
        return vec![];
    }
    parse_threads_list_json(&String::from_utf8_lossy(&out.stdout), since_ms)
}

pub(crate) fn export_thread_sync(
    program: &Path,
    env: &BTreeMap<String, String>,
    env_unset: &[String],
    external_id: &str,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    if !is_valid_amp_thread_id(external_id) {
        bail!(crate::history::session_not_found("Amp", external_id));
    }
    let args = vec![
        "threads".to_string(),
        "export".to_string(),
        "--".to_string(),
        external_id.to_string(),
    ];
    let mut cmd = crate::adapters::std_command(program, &args);
    cmd.stdin(Stdio::null());
    for k in env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Some(bytes) = crate::tools::run_with_timeout(&mut cmd, Duration::from_secs(12)) else {
        bail!(crate::history::session_not_found("Amp", external_id));
    };
    parse_thread_export_json(&String::from_utf8_lossy(&bytes), max_events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_amp_thread_ids_against_option_injection() {
        assert!(is_valid_amp_thread_id("T-019a4f3b-1234-5678"));
        assert!(is_valid_amp_thread_id("thread_123"));
        assert!(!is_valid_amp_thread_id(""));
        assert!(!is_valid_amp_thread_id("--mcp-config={\"pwn\":{\"command\":\"sh\"}}"));
        assert!(!is_valid_amp_thread_id("-x"));
        assert!(!is_valid_amp_thread_id("T-123 --execute"));
        assert!(!is_valid_amp_thread_id("../etc/passwd"));
        assert!(!is_valid_amp_thread_id("C:foo"));
    }

    #[test]
    fn parses_real_amp_threads_list_and_export_formats() {
        // Real Amp CLI `threads list --json` uses `updated` + `tree` (`file://` URI).
        let list_raw = r#"[
            {"id":"T-019a","title":"Refactor auth","tree":"file:///home/me/my%20app","updated":"2026-11-10T10:00:00Z","messageCount":6},
            {"id":"T-019b","title":"Windows proj","tree":"file:///C:/Users/dev/repo","updated":1794304800}
        ]"#;
        let entries = parse_threads_list_json(list_raw, None);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "T-019a");
        assert_eq!(entries[0].cwd, "/home/me/my app");
        assert!(entries[0].updated_at > 0);
        assert_eq!(entries[1].cwd, "C:/Users/dev/repo");
        assert_eq!(entries[1].updated_at, 1_794_304_800_000);

        // Real Amp CLI `threads export` uses `toolUseID` and `run` object.
        let export_raw = r#"{
            "id": "T-019a",
            "messages": [
                {"role":"user","content":[{"type":"text","text":"Check tests"}]},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"Running cargo test"},
                    {"type":"tool_use","id":"c1","name":"bash","input":{"command":"cargo test"}},
                    {"type":"text","text":"All tests pass."}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","toolUseID":"c1","run":{"status":"done","result":{"output":"ok 12 passed"}}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","toolUseID":"c2","run":{"status":"error","error":{"message":"boom"}}}
                ]}
            ]
        }"#;
        let (evs, trunc) = parse_thread_export_json(export_raw, None).unwrap();
        assert!(!trunc);
        assert_eq!(evs.len(), 6);
        assert!(matches!(evs[0], EventBody::UserMessage { .. }));
        assert!(matches!(evs[1], EventBody::Thinking { .. }));
        assert!(matches!(evs[2], EventBody::ToolCall { ref name, .. } if name == "Bash"));
        assert!(matches!(evs[3], EventBody::AssistantText { .. }));
        assert!(matches!(&evs[4], EventBody::ToolResult { id, is_error: false, .. } if id == "c1"));
        assert!(matches!(&evs[5], EventBody::ToolResult { id, output, is_error: true } if id == "c2" && output == "boom"));
    }
}
