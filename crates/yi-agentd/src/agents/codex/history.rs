//! Codex local rollout history scanning, offline reading, terminal discovery, and subagent logs.

use crate::adapters::codex;
use crate::history::{
    file_meta_pair, lookup_cached_path, mtime_ms, newest_matching_file, push_tail_event,
    read_tail_lines_window, remember_path, scan_indexed_files, subagent_source_label, walk_jsonl,
    SubagentDiskLog, TermCandidate, HEAD_FALLBACK_BUDGET, HEAD_SCAN_BUDGET, SMALL_FILE_THRESHOLD,
    TAIL_SCAN_WINDOWS,
};
use crate::store::CachedHistoryRow;
use crate::util::{now_ms, parse_iso, truncate};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use yi_proto::*;

/// Codex TUI sessions whose rollout was written since `since` (ms). Only `source: cli` (the interactive TUI)
pub fn codex_term_candidates(since: i64) -> Vec<TermCandidate> {
    codex_files()
        .into_iter()
        .filter_map(|p| {
            let updated = mtime_ms(&p)?;
            if updated < since {
                return None;
            }
            let mut first = String::new();
            BufReader::new(File::open(&p).ok()?).read_line(&mut first).ok()?;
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
                started: m["timestamp"].as_str().and_then(parse_iso)?,
                pid: None,
                updated,
            })
        })
        .collect()
}


pub(crate) fn codex_root() -> PathBuf {
    std::env::var("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::paths::home().join(".codex"))
        .join("sessions")
}

/// All Codex sessions directories (host default plus every managed account profile).
pub(crate) fn codex_roots() -> Vec<PathBuf> {
    let mut roots = vec![codex_root()];
    let acct_dir = crate::paths::base_dir().join("accounts").join("codex");
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let p = e.path().join("home").join("sessions");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
}


fn codex_files() -> Vec<PathBuf> {
    let mut v = vec![];
    for root in codex_roots() {
        walk_jsonl(&root, &mut v, 0);
    }
    v
}

pub fn codex_stem_matches_id(path: &Path, id: &str) -> bool {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return false;
    }
    path.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| {
        stem == id
            || stem.ends_with(&format!("-{id}"))
            || stem.ends_with(&format!("_{id}"))
    })
}

pub(crate) fn find_codex_file_in(sessions_dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    let mut candidates = vec![];
    walk_jsonl(sessions_dir, &mut candidates, 0);
    newest_matching_file(
        candidates
            .into_iter()
            .filter(|p| codex_stem_matches_id(p, id)),
    )
}

pub(crate) fn find_codex_file(id: &str) -> Option<PathBuf> {
    if let Some(p) = lookup_cached_path(super::ID, id) {
        return Some(p);
    }
    let p = newest_matching_file(
        codex_files()
            .into_iter()
            .filter(|p| codex_stem_matches_id(p, id)),
    )?;
    remember_path(super::ID, id, &p);
    Some(p)
}

pub(crate) fn scan_codex_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(
        &agent,
        codex_files(),
        index,
        since_ms,
        scan_codex_fast,
    )
}

/// Newer rollouts use event_msg/item_completed, older ones event_msg/user_message
fn codex_user_text(p: &Value) -> Option<String> {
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

fn scan_codex_fast(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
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
                        if let Some(t) = codex_user_text(pl) {
                            count += 1;
                            title.get_or_insert(t);
                        } else if pl["type"] == "agent_message"
                            || (pl["type"] == "item_completed" && pl["item"]["type"] == "AgentMessage")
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
    Some(HistoryEntry {
        agent: Some(AgentId::builtin(super::ID)),
        tool: ToolKind::Codex,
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

fn rollout_item_to_thread_item(item: &Value) -> Value {
    let t = item["type"].as_str().unwrap_or("");
    let mut out = json!({ "id": item["id"] });
    let camel = |s: &str| -> String {
        let mut c = s.chars();
        match c.next() {
            Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
            None => String::new(),
        }
    };
    out["type"] = json!(camel(t));
    match t {
        "AgentMessage" => {
            let text = item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
            out["text"] = json!(text);
        }
        "CommandExecution" => {
            out["command"] = item["command"].clone();
            out["cwd"] = item["cwd"].clone();
            out["status"] = json!(item["status"].as_str().map(|s| s.to_lowercase()).unwrap_or("completed".into()));
            out["aggregatedOutput"] = item["aggregated_output"].clone();
            out["exitCode"] = item["exit_code"].clone();
        }
        "FileChange" => {
            let changes: Vec<Value> = match &item["changes"] {
                Value::Array(a) => a.clone(),
                Value::Object(m) => m
                    .iter()
                    .map(|(path, c)| {
                        json!({"path": path, "diff": c["unified_diff"].as_str().or(c["diff"].as_str())})
                    })
                    .collect(),
                _ => vec![],
            };
            out["changes"] = json!(changes);
            out["status"] = json!("completed");
        }
        "Reasoning" => {
            out["summary"] = item["summary_text"].clone();
            out["content"] = item["raw_content"].clone();
        }
        _ => {}
    }
    out
}

pub(crate) fn read_codex_limited(p: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    let f = File::open(p)?;
    let mut out = vec![];
    let mut legacy = vec![];
    let mut saw_items = false;
    let mut truncated = false;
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
                    if let Some(t) = codex_user_text(pl) {
                        out.push(EventBody::UserMessage { text: t, images: vec![], origin: None });
                    }
                    continue;
                }
                out.extend(codex::item_events(&rollout_item_to_thread_item(item), false));
            }
            "user_message" => {
                if let Some(t) = codex_user_text(pl) {
                    legacy.push(EventBody::UserMessage { text: t, images: vec![], origin: None });
                }
            }
            "agent_message" => {
                if let Some(t) = pl["message"].as_str() {
                    legacy.push(EventBody::AssistantText {
                        id: format!("legacy-{}", legacy.len()),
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


/// Locate a Codex subagent rollout file by its thread ID, preferring the session's isolated `CODEX_HOME`.
pub fn find_codex_subagent_file(data_dir: Option<&Path>, task_id: &str) -> Option<PathBuf> {
    if !crate::adapters::is_valid_task_id(task_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        if let Some(p) = find_codex_file_in(&dir.join("sessions"), task_id) {
            return Some(p);
        }
    }
    find_codex_file(task_id)
}

/// Parse a Codex subagent rollout JSONL into structured events (bounded tail window).
/// Separates modern `item_completed` events from legacy `response_item`/`agent_reasoning`/`agent_message`
/// fallback events so mixed rollouts never emit duplicates or double-count `tool_uses`.
pub fn read_codex_subagent_log(p: &Path, max_events: usize) -> Result<SubagentDiskLog> {
    let f = File::open(p)?;
    let cap = max_events.clamp(1, 500);
    // Primary buffer: modern Codex `event_msg/item_completed` entries
    let mut primary_buf = std::collections::VecDeque::with_capacity(cap.min(256));
    let mut primary_seq = 0i64;
    let mut primary_truncated = false;
    let mut primary_tool_uses = 0u64;
    let mut primary_activity: Option<String> = None;
    let mut primary_detail: Option<String> = None;
    // Fallback buffer: legacy `response_item` + `agent_reasoning` + `agent_message` entries
    let mut fb_buf = std::collections::VecDeque::with_capacity(cap.min(256));
    let mut fb_seq = 0i64;
    let mut fb_truncated = false;
    let mut fb_tool_uses = 0u64;
    let mut fb_activity: Option<String> = None;
    let mut fb_detail: Option<String> = None;

    let mut prompt: Option<String> = None;
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    let mut total_tokens: Option<u64> = None;
    let mut fallback_ts = file_meta_pair(p).map(|(m, _)| m).unwrap_or_else(now_ms);
    let mut saw_items = false;

    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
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
        let line_type = v["type"].as_str().unwrap_or("");
        let pl = &v["payload"];
        if line_type == "response_item" {
            match pl["type"].as_str().unwrap_or("") {
                "function_call" | "custom_tool_call" => {
                    let call_id = pl["call_id"]
                        .as_str()
                        .or(pl["id"].as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = pl["name"].as_str().unwrap_or("tool").to_string();
                    let raw_args = pl["arguments"].as_str().or(pl["input"].as_str()).unwrap_or("");
                    let input: Value = serde_json::from_str(raw_args)
                        .unwrap_or_else(|_| Value::String(raw_args.to_string()));
                    let title = input["command"]
                        .as_str()
                        .or_else(|| input["cmd"].as_str())
                        .or_else(|| input["path"].as_str())
                        .or_else(|| input["file_path"].as_str())
                        .unwrap_or("")
                        .to_string();
                    fb_tool_uses += 1;
                    fb_activity = Some(name.clone());
                    fb_detail = (!title.is_empty()).then(|| truncate(&title, 120));
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::ToolCall { id: call_id, name, title, input, diffs: vec![] },
                        cap,
                        &mut fb_truncated,
                    );
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let call_id = pl["call_id"].as_str().unwrap_or("").to_string();
                    let output = pl["output"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| pl["output"].to_string());
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::ToolResult { id: call_id, output: truncate(&output, 64 * 1024), is_error: false },
                        cap,
                        &mut fb_truncated,
                    );
                }
                _ => {}
            }
            continue;
        }
        if line_type != "event_msg" {
            continue;
        }
        match pl["type"].as_str().unwrap_or("") {
            "item_completed" => {
                saw_items = true;
                let item = &pl["item"];
                if item["type"] == "UserMessage" {
                    if let Some(t) = codex_user_text(pl) {
                        if prompt.is_none() {
                            prompt = Some(truncate(&t, 16 * 1024));
                        } else {
                            push_tail_event(
                                &mut primary_buf,
                                &mut primary_seq,
                                ts,
                                EventBody::UserMessage { text: t, images: vec![], origin: None },
                                cap,
                                &mut primary_truncated,
                            );
                        }
                    }
                    continue;
                }
                for ev in codex::item_events(&rollout_item_to_thread_item(item), false) {
                    if let EventBody::ToolCall { name, title, .. } = &ev {
                        primary_tool_uses += 1;
                        primary_activity = Some(name.clone());
                        primary_detail = (!title.is_empty()).then(|| truncate(title, 120));
                    }
                    push_tail_event(&mut primary_buf, &mut primary_seq, ts, ev, cap, &mut primary_truncated);
                }
            }
            "user_message" => {
                if let Some(t) = codex_user_text(pl) {
                    if prompt.is_none() {
                        prompt = Some(truncate(&t, 16 * 1024));
                    }
                }
            }
            "agent_reasoning" => {
                if let Some(t) = pl["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let id = format!("r-{fb_seq}");
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::Thinking { id, text: t.to_string() },
                        cap,
                        &mut fb_truncated,
                    );
                }
            }
            "agent_message" => {
                if let Some(t) = pl["message"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let id = format!("m-{fb_seq}");
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::AssistantText { id, text: t.to_string() },
                        cap,
                        &mut fb_truncated,
                    );
                }
            }
            "token_count" => {
                let tu = &pl["info"]["total_token_usage"];
                let tot = tu["total_tokens"].as_u64().unwrap_or_else(|| {
                    tu["input_tokens"].as_u64().unwrap_or(0)
                        + tu["output_tokens"].as_u64().unwrap_or(0)
                });
                if tot > 0 {
                    total_tokens = Some(total_tokens.unwrap_or(0).max(tot));
                }
            }
            _ => {}
        }
    }

    let (events, tool_uses, activity, activity_detail, truncated) = if saw_items {
        (
            primary_buf.into_iter().collect(),
            primary_tool_uses,
            primary_activity,
            primary_detail,
            primary_truncated,
        )
    } else {
        (
            fb_buf.into_iter().collect(),
            fb_tool_uses,
            fb_activity,
            fb_detail,
            fb_truncated,
        )
    };

    Ok(SubagentDiskLog {
        events,
        prompt,
        started_at,
        ended_at,
        tool_uses,
        total_tokens,
        activity,
        activity_detail,
        truncated,
        source: subagent_source_label(p),
    })
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn large_codex_head_tail_scan_reads_first_user_past_128k_and_tail_ts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout-large.jsonl");
        let mut f = File::create(&p).unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-05-01T00:00:00Z","type":"session_meta","payload":{{"id":"codex-big-1","cwd":"/repo/app"}}}}"#
        )
        .unwrap();
        // Pad >150 KiB before the first real user message
        let pad = "x".repeat(16_000);
        for _ in 0..10 {
            writeln!(
                f,
                r#"{{"timestamp":"2026-05-01T00:00:01Z","type":"response_item","payload":{{"blob":"{pad}"}}}}"#
            )
            .unwrap();
        }
        writeln!(
            f,
            r#"{{"timestamp":"2026-05-01T00:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"Optimize history import speed"}}}}"#
        )
        .unwrap();
        // Pad another >400 KiB of tool outputs
        for _ in 0..28 {
            writeln!(
                f,
                r#"{{"timestamp":"2026-05-01T00:02:00Z","type":"response_item","payload":{{"blob":"{pad}"}}}}"#
            )
            .unwrap();
        }
        writeln!(
            f,
            r#"{{"timestamp":"2026-05-02T12:30:00Z","type":"event_msg","payload":{{"type":"agent_message","message":"done"}}}}"#
        )
        .unwrap();
        drop(f);
        let sz = std::fs::metadata(&p).unwrap().len();
        assert!(sz > SMALL_FILE_THRESHOLD);
        let e = scan_codex_fast(&p, 0, sz).unwrap();
        assert_eq!(e.id, "codex-big-1");
        assert_eq!(e.cwd, "/repo/app");
        assert_eq!(e.title, "Optimize history import speed");
        assert_eq!(e.updated_at, parse_iso("2026-05-02T12:30:00Z").unwrap());
        assert_eq!(e.message_count, None);
        assert_eq!(e.file_size, Some(sz));
    }

    #[test]
    fn codex_subagent_file_discovery_and_read() {
        let base = std::env::temp_dir().join(format!("yi-sub-codex-{}", uuid::Uuid::new_v4()));
        let day_dir = base.join("sessions").join("2026").join("12").join("08");
        std::fs::create_dir_all(&day_dir).unwrap();
        let f = day_dir.join("rollout-2026-12-08T01-00-00-sub-thread-99.jsonl");
        std::fs::write(
            &f,
            concat!(
                r#"{"timestamp":"2026-12-08T01:00:00Z","type":"session_meta","payload":{"id":"sub-thread-99","cwd":"/repo"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:02Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"Checking parser"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:04Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"shell_command","arguments":"{\"command\":\"cargo test\"}"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:09Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":4200}}}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:11Z","type":"event_msg","payload":{"type":"agent_message","message":"All checks passed."}}"#, "\n",
            ),
        )
        .unwrap();

        let found = find_codex_subagent_file(Some(&base), "sub-thread-99");
        assert_eq!(found.as_deref(), Some(f.as_path()));

        let log = read_codex_subagent_log(&f, 50).unwrap();
        assert_eq!(log.prompt, None);
        assert_eq!(log.tool_uses, 1);
        assert_eq!(log.total_tokens, Some(4200));
        assert_eq!(log.activity.as_deref(), Some("shell_command"));
        assert!(!log.truncated);
        assert!(log.events.len() >= 4);

        // Mixed rollout with BOTH legacy response_item/agent_reasoning/agent_message AND modern item_completed
        // must prefer item_completed exclusively without duplicating events or doubling tool_uses.
        let mixed = day_dir.join("rollout-2026-12-08T01-05-00-sub-mixed-1.jsonl");
        std::fs::write(
            &mixed,
            concat!(
                r#"{"timestamp":"2026-12-08T01:05:00Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"Thinking before call"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:01Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"shell_command","arguments":"{\"command\":\"cargo test\"}"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:02Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:02Z","type":"event_msg","payload":{"type":"agent_message","message":"Earlier duplicate"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:03Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c1","command":"cargo test","status":"completed","aggregated_output":"ok","exit_code":0}}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:04Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"m1","content":[{"type":"Text","text":"Final verified reply."}]}}}"#, "\n",
            ),
        )
        .unwrap();
        let mlog = read_codex_subagent_log(&mixed, 50).unwrap();
        assert_eq!(mlog.tool_uses, 1);
        assert_eq!(
            mlog.events.iter().filter(|e| matches!(e.body, EventBody::ToolCall { .. })).count(),
            1
        );
        assert_eq!(
            mlog.events.iter().filter(|e| matches!(e.body, EventBody::AssistantText { .. })).count(),
            1
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn codex_file_lookup_and_stem_matching() {
        let dir = tempfile::tempdir().unwrap();
        let newer_p = dir.path().join("acct/rollout-2026-11-02-tid-1.jsonl");
        let decoy_p = dir.path().join("acct/rollout-2026-11-02-tid-100.jsonl");
        std::fs::create_dir_all(newer_p.parent().unwrap()).unwrap();
        std::fs::write(&newer_p, "{}\n").unwrap();
        std::fs::write(&decoy_p, "{}\n").unwrap();
        let acct_sessions = dir.path().join("acct");
        assert_eq!(find_codex_file_in(&acct_sessions, "tid-1").as_ref(), Some(&newer_p));
        assert!(!codex_stem_matches_id(&decoy_p, "tid-1"));
        assert!(!codex_stem_matches_id(&decoy_p, "tid"));
    }
}
