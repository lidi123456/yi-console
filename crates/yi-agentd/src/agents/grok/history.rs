//! xAI Grok Build CLI local session discovery & offline `updates.jsonl` history reader.
//!
//! Layout: `<grok_home>/sessions/<encoded-cwd>/<session-id>/` containing:
//! - `summary.json`: session metadata (`info.id`, `info.cwd`, `generated_title`,
//!   `session_summary`, `created_at`, `updated_at`, `hidden`, `session_kind`)
//! - `updates.jsonl`: timestamped `SessionUpdateEnvelope` lines (`method: "session/update"`
//!   or `"_x.ai/session/update"`, `params`)
//! - `usage.json`: per-turn and cumulative session usage ledger

use crate::agents::common::{is_safe_session_id, non_empty_str};
use crate::history::{mtime_ms, scan_indexed_files, session_not_found};
use crate::store::CachedHistoryRow;
use crate::util::{parse_iso, truncate};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::*;

pub(crate) fn grok_home_for(home: &Path) -> PathBuf {
    if let Some(dir) = crate::tools::host_env_var("GROK_HOME") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return crate::paths::expand(trimmed);
        }
    }
    home.join(".grok")
}

pub(crate) fn grok_home() -> PathBuf {
    grok_home_for(&crate::paths::home())
}

/// All Grok session roots: `$GROK_HOME/sessions` (or `~/.grok/sessions`) plus every isolated
/// managed account profile home.
pub(crate) fn grok_session_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    };
    push_unique(grok_home().join("sessions"));
    let default_home = crate::paths::home().join(".grok").join("sessions");
    push_unique(default_home);
    let acct_dir = crate::paths::base_dir().join("accounts").join(super::ID);
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            push_unique(e.path().join("home").join("sessions"));
        }
    }
    roots
}

fn has_session_data(dir: &Path) -> bool {
    dir.join("updates.jsonl").is_file() || dir.join("summary.json").is_file()
}

pub(crate) fn find_session_dir_in(root: &Path, external_id: &str) -> Option<PathBuf> {
    let direct = root.join(external_id);
    if std::fs::symlink_metadata(&direct).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && has_session_data(&direct)
    {
        return Some(direct);
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return None;
    };
    for ws in rd.flatten() {
        let Ok(ft) = ws.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let cand = ws.path().join(external_id);
        if std::fs::symlink_metadata(&cand)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && has_session_data(&cand)
        {
            return Some(cand);
        }
    }
    None
}

/// Locate `<session_dir>/updates.jsonl`, strictly honoring `data_dir` when isolated.
pub(crate) fn find_session_updates_file(
    external_id: &str,
    data_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !is_safe_session_id(external_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        let sdir = find_session_dir_in(&dir.join("sessions"), external_id)?;
        let f = sdir.join("updates.jsonl");
        return f.is_file().then_some(f);
    }
    let mut best: Option<(i64, PathBuf)> = None;
    for root in grok_session_roots() {
        if let Some(sdir) = find_session_dir_in(&root, external_id) {
            let f = sdir.join("updates.jsonl");
            if f.is_file() {
                let mt = mtime_ms(&f).unwrap_or(0);
                if best.as_ref().is_none_or(|(bmt, _)| mt > *bmt) {
                    best = Some((mt, f));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

pub(crate) fn session_exists(external_id: &str, data_dir: Option<&Path>) -> bool {
    if !is_safe_session_id(external_id) {
        return false;
    }
    if let Some(dir) = data_dir {
        return find_session_dir_in(&dir.join("sessions"), external_id).is_some();
    }
    grok_session_roots()
        .into_iter()
        .any(|r| find_session_dir_in(&r, external_id).is_some())
}

#[derive(Default)]
pub(crate) struct GrokSummaryMeta {
    pub(crate) id: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) updated_ms: Option<i64>,
    pub(crate) model: Option<String>,
    pub(crate) hidden: bool,
    pub(crate) is_subagent: bool,
}

pub(crate) fn read_summary_meta(session_dir: &Path) -> GrokSummaryMeta {
    let Ok(raw) = std::fs::read_to_string(session_dir.join("summary.json")) else {
        return GrokSummaryMeta::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return GrokSummaryMeta::default();
    };
    let id = non_empty_str(&v["info"]["id"]).map(str::to_string);
    let cwd = non_empty_str(&v["info"]["cwd"])
        .or_else(|| non_empty_str(&v["source_workspace_dir"]))
        .map(str::to_string);
    let title = non_empty_str(&v["generated_title"])
        .or_else(|| non_empty_str(&v["session_summary"]))
        .map(str::to_string);
    let updated_ms = non_empty_str(&v["last_active_at"])
        .or_else(|| non_empty_str(&v["last_activity_at"]))
        .or_else(|| non_empty_str(&v["updated_at"]))
        .or_else(|| non_empty_str(&v["created_at"]))
        .and_then(parse_iso);
    let model = non_empty_str(&v["current_model_id"]).map(str::to_string);
    let hidden = v["hidden"].as_bool().unwrap_or(false);
    let kind = v["session_kind"].as_str().unwrap_or("");
    let is_subagent = matches!(kind, "subagent" | "subagent_fork");
    GrokSummaryMeta {
        id,
        cwd,
        title,
        updated_ms,
        model,
        hidden,
        is_subagent,
    }
}

fn collect_updates_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for ws in rd.flatten() {
        let Ok(ft) = ws.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let direct = ws.path().join("updates.jsonl");
        if direct.is_file() {
            out.push(direct);
            continue;
        }
        let Ok(rd2) = std::fs::read_dir(ws.path()) else {
            continue;
        };
        for sess in rd2.flatten() {
            let Ok(sft) = sess.file_type() else {
                continue;
            };
            if sft.is_symlink() || !sft.is_dir() {
                continue;
            }
            let f = sess.path().join("updates.jsonl");
            if f.is_file() {
                out.push(f);
            }
        }
    }
}

fn content_block_text(c: &Value) -> String {
    match c["type"].as_str().unwrap_or("") {
        "text" => c["text"].as_str().unwrap_or("").to_string(),
        "resource" => c["resource"]["text"].as_str().unwrap_or("").to_string(),
        _ => String::new(),
    }
}

fn extract_first_user_preview(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut buf = String::new();
    let mut collecting = false;
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let u = if v.get("method").is_some() {
            if v["method"].as_str() != Some("session/update") {
                continue;
            }
            &v["params"]["update"]
        } else {
            &v["update"]
        };
        match u["sessionUpdate"].as_str().unwrap_or("") {
            "user_message_chunk" => {
                collecting = true;
                buf.push_str(&content_block_text(&u["content"]));
                if buf.len() >= 160 {
                    break;
                }
            }
            _ if collecting => break,
            _ => {}
        }
    }
    let clean = buf.split_whitespace().collect::<Vec<_>>().join(" ");
    (!clean.is_empty()).then(|| truncate(&clean, 100))
}

fn scan_one_grok_session(path: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let session_dir = path.parent()?;
    let dir_id = session_dir.file_name()?.to_str()?;
    if !is_safe_session_id(dir_id) {
        return None;
    }
    let meta = read_summary_meta(session_dir);
    if meta.hidden || meta.is_subagent {
        return None;
    }
    let id = meta.id.unwrap_or_else(|| dir_id.to_string());
    let cwd = meta.cwd.unwrap_or_default();
    let title = meta
        .title
        .or_else(|| extract_first_user_preview(path))
        .unwrap_or_default();
    if title.is_empty() && cwd.is_empty() {
        return None;
    }
    let updated_at = meta.updated_ms.unwrap_or(mtime).max(mtime);
    Some(HistoryEntry {
        id,
        agent: Some(AgentId::builtin(super::ID)),
        tool: ToolKind::Acp,
        cwd,
        title: truncate(&title, 120),
        updated_at,
        message_count: None,
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: false,
    })
}

pub(crate) fn scan_grok_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (
    Vec<(HistoryEntry, PathBuf)>,
    Vec<CachedHistoryRow>,
    Vec<String>,
    bool,
) {
    let mut files = Vec::new();
    for root in grok_session_roots() {
        collect_updates_files(&root, &mut files);
    }
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, files, index, since_ms, scan_one_grok_session)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Seg {
    User,
    Agent,
    Thought,
}

#[derive(Default)]
struct OfflineTool {
    name: String,
    title: String,
    input: Value,
    diffs: Vec<FileDiff>,
    done: bool,
}

fn flush_seg(seg: &mut Option<(Seg, String)>, msg_seq: &mut u64, out: &mut Vec<EventBody>) {
    let Some((kind, text)) = seg.take() else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    match kind {
        Seg::User => out.push(EventBody::UserMessage {
            text,
            images: vec![],
            origin: None,
        }),
        Seg::Agent => {
            *msg_seq += 1;
            out.push(EventBody::AssistantText {
                id: format!("m{}", *msg_seq),
                text,
            });
        }
        Seg::Thought => {
            *msg_seq += 1;
            out.push(EventBody::Thinking {
                id: format!("t{}", *msg_seq),
                text,
            });
        }
    }
}

fn extract_raw_output(v: &Value) -> String {
    if v.is_null() {
        return String::new();
    }
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(s) = v["output"].as_str() {
        return s.to_string();
    }
    if let Some(s) = v["text"].as_str() {
        return s.to_string();
    }
    let mut parts = Vec::new();
    for k in ["stdout", "stderr"] {
        if let Some(s) = v[k].as_str().filter(|s| !s.is_empty()) {
            parts.push(s.to_string());
        }
    }
    if parts.is_empty() {
        if let Some(s) = v["exit_status"].as_str().filter(|s| !s.is_empty()) {
            parts.push(s.to_string());
        }
    }
    if parts.is_empty() {
        v.to_string()
    } else {
        parts.join("\n")
    }
}

pub(crate) fn parse_updates_jsonl(raw: &str) -> Vec<EventBody> {
    let mut out = Vec::new();
    let mut seg: Option<(Seg, String)> = None;
    let mut msg_seq: u64 = 0;
    let mut tools: HashMap<String, OfflineTool> = HashMap::new();

    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (method, params) = if let Some(m) = v["method"].as_str() {
            (m, &v["params"])
        } else {
            ("session/update", &v)
        };
        if method == "_x.ai/session/update" || method == "x.ai/session_notification" {
            let u = &params["update"];
            if u["sessionUpdate"].as_str() == Some("auto_compact_completed") {
                flush_seg(&mut seg, &mut msg_seq, &mut out);
                out.push(EventBody::Compact {
                    phase: "done".into(),
                    trigger: Some("auto".into()),
                    pre_tokens: u["tokens_before"].as_u64(),
                    post_tokens: u["tokens_after"].as_u64(),
                    duration_ms: u["elapsed_ms"].as_u64(),
                });
            }
            continue;
        }
        if method != "session/update" {
            continue;
        }
        let u = &params["update"];
        match u["sessionUpdate"].as_str().unwrap_or("") {
            "user_message_chunk" => {
                let text = content_block_text(&u["content"]);
                if !text.is_empty() {
                    if !matches!(seg, Some((Seg::User, _))) {
                        flush_seg(&mut seg, &mut msg_seq, &mut out);
                        seg = Some((Seg::User, String::new()));
                    }
                    if let Some((_, buf)) = seg.as_mut() {
                        buf.push_str(&text);
                    }
                }
            }
            "agent_message_chunk" => {
                let text = content_block_text(&u["content"]);
                if !text.is_empty() {
                    if !matches!(seg, Some((Seg::Agent, _))) {
                        flush_seg(&mut seg, &mut msg_seq, &mut out);
                        seg = Some((Seg::Agent, String::new()));
                    }
                    if let Some((_, buf)) = seg.as_mut() {
                        buf.push_str(&text);
                    }
                }
            }
            "agent_thought_chunk" => {
                let text = content_block_text(&u["content"]);
                if !text.is_empty() {
                    if !matches!(seg, Some((Seg::Thought, _))) {
                        flush_seg(&mut seg, &mut msg_seq, &mut out);
                        seg = Some((Seg::Thought, String::new()));
                    }
                    if let Some((_, buf)) = seg.as_mut() {
                        buf.push_str(&text);
                    }
                }
            }
            "tool_call" | "tool_call_update" => {
                flush_seg(&mut seg, &mut msg_seq, &mut out);
                let id = u["toolCallId"].as_str().unwrap_or("").to_string();
                if id.is_empty() {
                    continue;
                }
                let known = tools.contains_key(&id);
                let t = tools.entry(id.clone()).or_default();
                let before = (t.name.clone(), t.title.clone(), t.diffs.len(), t.input.clone());
                if let Some(title) = u["title"].as_str() {
                    t.title = title.to_string();
                }
                if t.name.is_empty() || matches!(t.name.as_str(), "tool" | "other") {
                    if let Some(resolved) = super::dialect::extract_grok_tool_name(u)
                        .or_else(|| non_empty_str(&u["name"]))
                    {
                        t.name = resolved.to_string();
                    } else if t.name.is_empty() {
                        t.name = non_empty_str(&u["kind"]).unwrap_or("tool").to_string();
                    }
                }
                if !u["rawInput"].is_null() {
                    t.input = u["rawInput"].clone();
                }
                let mut texts = Vec::new();
                for c in u["content"].as_array().into_iter().flatten() {
                    match c["type"].as_str().unwrap_or("") {
                        "diff" => {
                            let d = FileDiff {
                                path: c["path"].as_str().unwrap_or("").to_string(),
                                old_text: c["oldText"].as_str().map(str::to_string),
                                new_text: c["newText"].as_str().map(str::to_string),
                                unified: None,
                            };
                            if !t.diffs.contains(&d) {
                                t.diffs.push(d);
                            }
                        }
                        "content" => {
                            let txt = content_block_text(&c["content"]);
                            if !txt.is_empty() {
                                texts.push(txt);
                            }
                        }
                        _ => {}
                    }
                }
                let after = (t.name.clone(), t.title.clone(), t.diffs.len(), t.input.clone());
                if (u["sessionUpdate"] == "tool_call" && !known) || (!t.done && before != after) {
                    out.push(EventBody::ToolCall {
                        id: id.clone(),
                        name: t.name.clone(),
                        title: t.title.clone(),
                        input: t.input.clone(),
                        diffs: t.diffs.clone(),
                    });
                }
                let status = u["status"].as_str().unwrap_or("");
                if (status == "completed" || status == "failed") && !t.done {
                    t.done = true;
                    let mut output = texts.join("\n");
                    if output.is_empty() {
                        output = extract_raw_output(&u["rawOutput"]);
                    }
                    out.push(EventBody::ToolResult {
                        id,
                        output: truncate(&output, 64 * 1024),
                        is_error: status == "failed",
                    });
                }
            }
            "plan" => {
                flush_seg(&mut seg, &mut msg_seq, &mut out);
                let entries = u["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|e| PlanEntry {
                        content: e["content"].as_str().unwrap_or("").to_string(),
                        status: e["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect();
                out.push(EventBody::Plan {
                    entries,
                    session_scoped: false,
                });
            }
            _ => {}
        }
    }

    flush_seg(&mut seg, &mut msg_seq, &mut out);
    out
}

pub(crate) fn read_limited(
    external_id: &str,
    data_dir: Option<&Path>,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
    let Some(file) = find_session_updates_file(external_id, data_dir) else {
        return Err(session_not_found(super::ID, external_id));
    };
    let raw = std::fs::read_to_string(&file)?;
    let all = parse_updates_jsonl(&raw);
    let total = all.len() as u64;
    if let Some(limit) = max_events {
        if all.len() > limit {
            let tail = all[all.len() - limit..].to_vec();
            return Ok((tail, true, Some(total)));
        }
    }
    Ok((all, false, Some(total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_updates_jsonl_reconstructs_conversation_and_tools() {
        let jsonl = [
            r#"{"timestamp":1700000001,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Hello "}}}}"#,
            r#"{"timestamp":1700000001,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Grok"}}}}"#,
            r#"{"timestamp":1700000002,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Thinking..."}}}}"#,
            r#"{"timestamp":1700000003,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"tc-1","kind":"other","title":"Run ls","_meta":{"x.ai/tool":{"name":"bash","label":"Bash"}},"rawInput":{"command":"ls"}}}}"#,
            r#"{"timestamp":1700000004,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc-1","status":"completed","rawOutput":{"stdout":"Cargo.toml","stderr":"warn: dirty"}}}}"#,
            r#"{"timestamp":1700000005,"method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done!"}}}}"#,
        ]
        .join("\n");
        let evs = parse_updates_jsonl(&jsonl);
        assert_eq!(evs.len(), 5);
        assert!(matches!(&evs[0], EventBody::UserMessage { text, .. } if text == "Hello Grok"));
        assert!(matches!(&evs[1], EventBody::Thinking { text, .. } if text == "Thinking..."));
        assert!(matches!(&evs[2], EventBody::ToolCall { id, name, .. } if id == "tc-1" && name == "bash"));
        assert!(matches!(&evs[3], EventBody::ToolResult { id, output, is_error } if id == "tc-1" && output == "Cargo.toml\nwarn: dirty" && !is_error));
        assert!(matches!(&evs[4], EventBody::AssistantText { text, .. } if text == "Done!"));
    }

    #[test]
    fn scan_and_read_limited_from_temp_session_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let sdir = tmp.path().join("sessions").join("-tmp-repo").join("sess-abc");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(
            sdir.join("summary.json"),
            r#"{"info":{"id":"sess-abc","cwd":"/tmp/repo"},"generated_title":"Fix parser","created_at":"2026-12-18T01:00:00Z","updated_at":"2026-12-18T02:00:00Z","last_active_at":"2026-12-18T05:30:00Z","current_model_id":"grok-4"}"#,
        )
        .unwrap();
        std::fs::write(
            sdir.join("updates.jsonl"),
            r#"{"timestamp":1700000001,"method":"session/update","params":{"sessionId":"sess-abc","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Hi"}}}}
{"timestamp":1700000002,"method":"session/update","params":{"sessionId":"sess-abc","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello"}}}}"#,
        )
        .unwrap();

        let meta = read_summary_meta(&sdir);
        assert_eq!(meta.updated_ms, parse_iso("2026-12-18T05:30:00Z"));
        assert!(session_exists("sess-abc", Some(tmp.path())));
        let (evs, trunc, total) = read_limited("sess-abc", Some(tmp.path()), Some(1)).unwrap();
        assert!(trunc);
        assert_eq!(total, Some(2));
        assert_eq!(evs.len(), 1);
        assert!(matches!(&evs[0], EventBody::AssistantText { text, .. } if text == "Hello"));
    }
}
