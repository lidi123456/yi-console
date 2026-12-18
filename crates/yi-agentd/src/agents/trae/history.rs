//! TRAE local rollout history scanning, offline reading, and terminal session discovery.

use crate::history::{
    lookup_cached_path, mtime_ms, newest_matching_file, read_tail_lines_window, remember_path,
    scan_indexed_files, walk_jsonl, TermCandidate, HEAD_FALLBACK_BUDGET, HEAD_SCAN_BUDGET,
    SMALL_FILE_THRESHOLD, TAIL_SCAN_WINDOWS,
};
use crate::store::CachedHistoryRow;
use crate::util::{parse_iso, truncate};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use yi_proto::*;

pub(crate) fn trae_home_default() -> PathBuf {
    crate::tools::host_env_var("TRAE_HOME")
        .filter(|s| !s.trim().is_empty())
        .map(|d| crate::paths::expand(&d))
        .unwrap_or_else(|| crate::paths::home().join(".trae"))
}

pub(crate) fn traecli_home_default() -> PathBuf {
    crate::tools::host_env_var("TRAECLI_HOME")
        .filter(|s| !s.trim().is_empty())
        .map(|d| crate::paths::expand(&d))
        .unwrap_or_else(|| trae_home_default().join("cli"))
}

pub(crate) fn trae_root() -> PathBuf {
    traecli_home_default().join("sessions")
}

/// All TRAE sessions directories (host default plus legacy `~/.trae/sessions` and every managed account profile).
pub(crate) fn trae_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !roots.contains(&p) {
            roots.push(p);
        }
    };
    push_unique(trae_root());
    push_unique(trae_home_default().join("sessions"));
    let acct_dir = crate::paths::base_dir().join("accounts").join(super::ID);
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let home = e.path().join("home");
            for p in [home.join("sessions"), home.join("cli").join("sessions")] {
                if p.is_dir() {
                    push_unique(p);
                }
            }
        }
    }
    roots
}

fn trae_files() -> Vec<PathBuf> {
    let mut v = vec![];
    for root in trae_roots() {
        walk_jsonl(&root, &mut v, 0);
    }
    v
}

pub(crate) fn stem_matches_id(path: &Path, id: &str) -> bool {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return false;
    }
    path.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| {
        stem == id || stem.ends_with(&format!("-{id}")) || stem.ends_with(&format!("_{id}"))
    })
}

pub(crate) fn find_trae_file_in(trae_home: &Path, id: &str) -> Option<PathBuf> {
    if !crate::agents::common::is_safe_session_id(id) {
        return None;
    }
    let search_dirs = if trae_home.file_name().and_then(|s| s.to_str()) == Some("sessions") {
        vec![trae_home.to_path_buf()]
    } else {
        vec![
            trae_home.join("sessions"),
            trae_home.join("cli").join("sessions"),
        ]
    };
    let mut candidates = vec![];
    for dir in search_dirs {
        walk_jsonl(&dir, &mut candidates, 0);
    }
    newest_matching_file(candidates.into_iter().filter(|p| stem_matches_id(p, id)))
}

/// Strictly honors `data_dir` when provided (never falls back to global roots when isolated).
pub(crate) fn find_trae_file(id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
    if !crate::agents::common::is_safe_session_id(id) {
        return None;
    }
    if let Some(dir) = data_dir {
        return find_trae_file_in(dir, id);
    }
    let mut candidates: Vec<PathBuf> = trae_files()
        .into_iter()
        .filter(|p| stem_matches_id(p, id))
        .collect();
    if let Some(cached) = lookup_cached_path(super::ID, id) {
        if stem_matches_id(&cached, id) && cached.is_file() && !candidates.contains(&cached) {
            candidates.push(cached);
        }
    }
    let p = newest_matching_file(candidates)?;
    remember_path(super::ID, id, &p);
    Some(p)
}

pub(crate) fn session_exists(id: &str, data_dir: Option<&Path>) -> bool {
    find_trae_file(id, data_dir).is_some()
}

pub(crate) fn trae_term_candidates(since: i64) -> Vec<TermCandidate> {
    trae_files()
        .into_iter()
        .filter_map(|p| {
            let updated = mtime_ms(&p)?;
            if updated < since {
                return None;
            }
            let mut first = String::new();
            BufReader::new(File::open(&p).ok()?)
                .read_line(&mut first)
                .ok()?;
            let v: Value = serde_json::from_str(&first).ok()?;
            if v["type"] != "session_meta" {
                return None;
            }
            let m = &v["payload"];
            if !(m["source"].is_null() || m["source"] == "cli") {
                return None;
            }
            Some(TermCandidate {
                id: m["id"].as_str()?.to_string(),
                cwd: m["cwd"].as_str()?.to_string(),
                started: m["timestamp"]
                    .as_str()
                    .and_then(parse_iso)
                    .or_else(|| v["timestamp"].as_str().and_then(parse_iso))
                    .unwrap_or(updated),
                pid: None,
                updated,
            })
        })
        .collect()
}

pub(crate) fn scan_trae_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, trae_files(), index, since_ms, scan_trae_fast)
}

fn trae_user_text(p: &Value) -> Option<String> {
    let t = match p["type"].as_str()? {
        "user_message" => p["message"].as_str()?.to_string(),
        "item_completed" if p["item"]["type"] == "UserMessage" => p["item"]["content"]
            .as_array()?
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let t = t.trim();
    (!t.is_empty() && !t.starts_with('<')).then(|| t.to_string())
}

fn scan_trae_fast(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let mut f = File::open(p).ok()?;
    let mut id = String::new();
    let mut cwd = String::new();
    let mut title: Option<String> = None;
    let mut count = 0u64;
    let mut last_ts = 0i64;
    let small = size <= SMALL_FILE_THRESHOLD;

    let mut bytes_read = 0u64;
    for line in BufReader::new(&f).lines().map_while(Result::ok) {
        bytes_read += line.len() as u64 + 1;
        if line.contains("session_meta") || line.contains("\"event_msg\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                    last_ts = last_ts.max(ts);
                }
                let pl = &v["payload"];
                match v["type"].as_str() {
                    Some("session_meta") => {
                        id = pl["id"].as_str().unwrap_or("").to_string();
                        cwd = pl["cwd"].as_str().unwrap_or("").to_string();
                    }
                    Some("event_msg") => {
                        if let Some(t) = trae_user_text(pl) {
                            count += 1;
                            title.get_or_insert(t);
                        } else if pl["type"] == "agent_message"
                            || (pl["type"] == "item_completed"
                                && pl["item"]["type"] == "AgentMessage")
                        {
                            count += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !small {
            let have_head = !id.is_empty() && !cwd.is_empty() && title.is_some();
            let budget = if title.is_some() {
                HEAD_SCAN_BUDGET
            } else {
                HEAD_FALLBACK_BUDGET
            };
            if have_head || bytes_read >= budget {
                break;
            }
        }
    }

    if !small {
        let mut saw_tail_ts = false;
        for &win in TAIL_SCAN_WINDOWS {
            for line in read_tail_lines_window(&mut f, size, win) {
                if !line.contains("\"timestamp\"") {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                        last_ts = last_ts.max(ts);
                        saw_tail_ts = true;
                    }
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

    if id.is_empty() || (count == 0 && title.is_none()) {
        return None;
    }
    let agent = AgentId::builtin(super::ID);
    Some(HistoryEntry {
        tool: agent.legacy_tool_fallback(),
        agent: Some(agent),
        id,
        cwd,
        title: truncate(&title.unwrap_or_default(), 100),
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

fn rollout_item_events(item: &Value, seq: usize) -> Vec<EventBody> {
    let id = item["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("tr-item-{seq}"));
    match item["type"].as_str().unwrap_or("") {
        "AgentMessage" => {
            let text = item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
            if text.is_empty() {
                vec![]
            } else {
                vec![EventBody::AssistantText { id, text }]
            }
        }
        "Reasoning" => {
            let summary = item["summary_text"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            let raw = item["raw_content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            let text = if !summary.is_empty() { summary } else { raw };
            if text.is_empty() {
                vec![]
            } else {
                vec![EventBody::Thinking { id, text }]
            }
        }
        "CommandExecution" => {
            let cmd = item["command"].as_str().unwrap_or("").to_string();
            let raw_output = item["aggregated_output"].as_str().unwrap_or("");
            let exit = item["exit_code"].as_i64().unwrap_or(0);
            let status_err = item["status"]
                .as_str()
                .map(|s| s.to_ascii_lowercase())
                .is_some_and(|s| {
                    matches!(s.as_str(), "failed" | "error" | "declined" | "cancelled")
                });
            vec![
                EventBody::ToolCall {
                    id: id.clone(),
                    name: "Bash".into(),
                    title: truncate(&cmd, 200),
                    input: json!({ "command": cmd }),
                    diffs: vec![],
                },
                EventBody::ToolResult {
                    id,
                    output: truncate(raw_output, 65536),
                    is_error: exit != 0 || status_err,
                },
            ]
        }
        "FileChange" => {
            let mut diffs = vec![];
            match &item["changes"] {
                Value::Array(arr) => {
                    for c in arr {
                        let path = c["path"].as_str().unwrap_or("").to_string();
                        let diff = c["diff"]
                            .as_str()
                            .or_else(|| c["unified_diff"].as_str())
                            .unwrap_or("")
                            .to_string();
                        if !path.is_empty() {
                            diffs.push(FileDiff {
                                path,
                                old_text: None,
                                new_text: None,
                                unified: (!diff.is_empty()).then_some(diff),
                            });
                        }
                    }
                }
                Value::Object(map) => {
                    for (path, c) in map {
                        let diff = c["unified_diff"]
                            .as_str()
                            .or_else(|| c["diff"].as_str())
                            .unwrap_or("")
                            .to_string();
                        diffs.push(FileDiff {
                            path: path.clone(),
                            old_text: None,
                            new_text: None,
                            unified: (!diff.is_empty()).then_some(diff),
                        });
                    }
                }
                _ => {}
            }
            if diffs.is_empty() {
                vec![]
            } else {
                let title = diffs
                    .first()
                    .map(|d| d.path.clone())
                    .unwrap_or_else(|| "Update".into());
                let status = item["status"].as_str().unwrap_or("");
                let is_error = matches!(
                    status.to_ascii_lowercase().as_str(),
                    "failed" | "error" | "declined" | "rejected"
                );
                let output = item["error"]
                    .as_str()
                    .or_else(|| item["error"]["message"].as_str())
                    .unwrap_or("")
                    .to_string();
                vec![
                    EventBody::ToolCall {
                        id: id.clone(),
                        name: "Update".into(),
                        title,
                        input: json!({}),
                        diffs,
                    },
                    EventBody::ToolResult {
                        id,
                        output: truncate(&output, 65536),
                        is_error,
                    },
                ]
            }
        }
        _ => vec![],
    }
}

pub(crate) fn read_trae_limited(
    p: &Path,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let f = File::open(p)?;
    let mut out = vec![];
    let mut legacy = vec![];
    let mut saw_items = false;
    let mut truncated = false;
    let mut seq = 0usize;

    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if let Some(cap) = max_events {
            if (saw_items && out.len() >= cap) || (!saw_items && legacy.len() >= cap) {
                truncated = true;
                break;
            }
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["type"] != "event_msg" {
            continue;
        }
        let pl = &v["payload"];
        match pl["type"].as_str().unwrap_or("") {
            "item_completed" => {
                saw_items = true;
                let item = &pl["item"];
                if item["type"] == "UserMessage" {
                    if let Some(t) = trae_user_text(pl) {
                        out.push(EventBody::UserMessage {
                            text: t,
                            images: vec![],
                            origin: None,
                        });
                    }
                    continue;
                }
                seq += 1;
                out.extend(rollout_item_events(item, seq));
            }
            "user_message" => {
                if let Some(t) = trae_user_text(pl) {
                    legacy.push(EventBody::UserMessage {
                        text: t,
                        images: vec![],
                        origin: None,
                    });
                }
            }
            "agent_message" => {
                if let Some(t) = pl["message"].as_str() {
                    legacy.push(EventBody::AssistantText {
                        id: format!("tr-legacy-{}", legacy.len()),
                        text: t.to_string(),
                    });
                }
            }
            _ => {}
        }
    }

    let mut res = if saw_items { out } else { legacy };
    if let Some(cap) = max_events {
        if res.len() > cap {
            res.truncate(cap);
            truncated = true;
        }
    }
    Ok((res, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_trae_file_in_supports_cli_sessions_sessions_leaf_and_unsafe_id_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("trae-home");
        let cli_rollout = home
            .join("cli")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("18")
            .join("rollout-sess-1.jsonl");
        std::fs::create_dir_all(cli_rollout.parent().unwrap()).unwrap();
        std::fs::write(&cli_rollout, "{}\n").unwrap();

        assert_eq!(find_trae_file_in(&home, "sess-1"), Some(cli_rollout.clone()));

        // Passing a directory already named `sessions` must scan it directly
        // without appending `sessions/` or `cli/sessions/`.
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        let direct = sessions_dir.join("rollout-direct-1.jsonl");
        std::fs::write(&direct, "{}\n").unwrap();
        assert_eq!(find_trae_file_in(&sessions_dir, "direct-1"), Some(direct));

        // Unsafe session IDs are rejected.
        for bad in ["", "../escape", "a/b", "a\\b", "has space"] {
            assert_eq!(find_trae_file_in(&home, bad), None, "bad={bad:?}");
        }
    }
}
