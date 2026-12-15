//! CodeBuddy local history scanning.

use crate::history::{
    find_jsonl_by_stem, jsonl_files, projects_root, read_tail_lines_window, scan_indexed_files,
    HEAD_FALLBACK_BUDGET, HEAD_SCAN_BUDGET, SMALL_FILE_THRESHOLD, TAIL_SCAN_WINDOWS,
};
use crate::store::CachedHistoryRow;
use crate::util::truncate;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use yi_proto::*;

pub(crate) fn codebuddy_root() -> PathBuf {
    projects_root(".codebuddy")
}

pub(crate) fn find_codebuddy_file(id: &str) -> Option<PathBuf> {
    find_jsonl_by_stem(&codebuddy_root(), id)
}

pub(crate) fn scan_codebuddy_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(
        &agent,
        jsonl_files(&codebuddy_root()),
        index,
        since_ms,
        scan_codebuddy_fast,
    )
}

/// CodeBuddy session files: each line is {type:"message", role, content:[{type:"input_text"|"output_text", text}], sessionId, cwd, timestamp(ms)},
/// plus {type:"ai-title", aiTitle}. Only listed here; content is replayed through ACP after "continue session"
#[cfg(test)]
fn scan_codebuddy(p: &Path, mtime: i64) -> Option<HistoryEntry> {
    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    scan_codebuddy_fast(p, mtime, size)
}

fn scan_codebuddy_fast(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let mut f = File::open(p).ok()?;
    let mut id = p.file_stem()?.to_str()?.to_string();
    let mut cwd = String::new();
    let mut first_user: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut count = 0u64;
    let mut last_ts = 0i64;
    let small = size <= SMALL_FILE_THRESHOLD;

    let mut bytes_read = 0u64;
    for line in BufReader::new(&f).lines().map_while(Result::ok) {
        bytes_read += line.len() as u64 + 1;
        if line.contains("\"type\":\"message\"") || line.contains("\"type\":\"ai-title\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if v["type"] == "ai-title" {
                    ai_title = v["aiTitle"].as_str().map(str::to_string);
                } else {
                    if cwd.is_empty() {
                        cwd = v["cwd"].as_str().unwrap_or("").to_string();
                    }
                    if let Some(s) = v["sessionId"].as_str() {
                        id = s.to_string();
                    }
                    if let Some(ts) = v["timestamp"].as_i64() {
                        last_ts = last_ts.max(ts);
                    }
                    let text: String = v["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    match v["role"].as_str() {
                        Some("user")
                            if !v["providerData"]["skipRun"].as_bool().unwrap_or(false)
                                && !text.trim_start().starts_with('<') =>
                        {
                            if !text.trim().is_empty() {
                                count += 1;
                                first_user.get_or_insert(text);
                            }
                        }
                        Some("assistant") if !text.trim().is_empty() => count += 1,
                        _ => {}
                    }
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
                if !line.contains("\"type\":\"message\"") && !line.contains("\"type\":\"ai-title\"") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if v["type"] == "ai-title" {
                    if let Some(s) = v["aiTitle"].as_str() {
                        ai_title = Some(s.to_string());
                    }
                } else if let Some(ts) = v["timestamp"].as_i64() {
                    last_ts = last_ts.max(ts);
                    saw_tail_ts = true;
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

    if first_user.is_none() {
        return None;
    }
    Some(HistoryEntry {
        agent: Some(AgentId::builtin(super::ID)),
        tool: ToolKind::Codebuddy,
        id,
        cwd,
        title: truncate(&ai_title.or(first_user).unwrap_or_default(), 100),
        updated_at: if last_ts > 0 { last_ts } else { mtime },
        message_count: small.then_some(count),
        readable: false,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: false,
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan() {
        let d = std::env::temp_dir().join(format!("ah-cb-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("s1.jsonl");
        std::fs::write(&p, concat!(
            r#"{"id":"a","timestamp":1,"type":"message","role":"user","content":[{"type":"input_text","text":"<command-name>/clear</command-name>"}],"providerData":{"skipRun":true},"sessionId":"s1","cwd":"d:\\x"}"#, "\n",
            r#"{"id":"b","timestamp":5,"type":"message","role":"user","content":[{"type":"input_text","text":"Write a command for me"}],"sessionId":"s1","cwd":"d:\\x"}"#, "\n",
            r#"{"id":"c","timestamp":9,"type":"message","role":"assistant","content":[{"type":"output_text","text":"Sure"}],"sessionId":"s1","cwd":"d:\\x"}"#, "\n",
        )).unwrap();
        let e = scan_codebuddy(&p, 0).unwrap();
        assert_eq!((e.id.as_str(), e.cwd.as_str(), e.title.as_str(), e.message_count, e.updated_at), ("s1", "d:\\x", "Write a command for me", Some(2), 9));
        let _ = std::fs::remove_dir_all(&d);
    }
}
