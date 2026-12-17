//! Kimi Code CLI local session discovery & offline `wire.jsonl` history reader.

use crate::agents::common::{is_safe_session_id, non_empty_str};
use crate::history::{mtime_ms, scan_indexed_files, session_not_found};
use crate::store::CachedHistoryRow;
use crate::util::truncate;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::*;

pub(crate) fn kimi_home() -> PathBuf {
    if let Some(dir) = crate::tools::host_env_var("KIMI_CODE_HOME") {
        return crate::paths::expand(&dir);
    }
    crate::paths::home().join(".kimi-code")
}

/// All Kimi session directories: `$KIMI_CODE_HOME/sessions`, legacy `~/.kimi/sessions`,
/// and every isolated managed account profile.
pub(crate) fn kimi_session_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    };
    push_unique(kimi_home().join("sessions"));
    push_unique(crate::paths::home().join(".kimi").join("sessions"));
    let acct_dir = crate::paths::base_dir().join("accounts").join(super::ID);
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            push_unique(e.path().join("home").join("sessions"));
        }
    }
    roots
}

fn resolve_work_dir_from_kimi_json(session_dir: &Path) -> Option<String> {
    let parent = session_dir.parent()?;
    let hash_name = parent.file_name()?.to_str()?;
    let sessions_dir = parent.parent()?;
    if sessions_dir.file_name().and_then(|s| s.to_str()) != Some("sessions") {
        return None;
    }
    let kimi_root = sessions_dir.parent()?;
    let raw = std::fs::read_to_string(kimi_root.join("kimi.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let wd = &v["work_dirs"];
    if let Some(arr) = wd.as_array() {
        for item in arr {
            let Some(path) = non_empty_str(&item["path"]) else {
                continue;
            };
            if non_empty_str(&item["hash"])
                .or_else(|| non_empty_str(&item["id"]))
                .is_some_and(|h| h.eq_ignore_ascii_case(hash_name))
            {
                return Some(path.to_string());
            }
            let digest = format!("{:x}", md5::compute(path.as_bytes()));
            if digest.eq_ignore_ascii_case(hash_name) {
                return Some(path.to_string());
            }
        }
    } else if let Some(obj) = wd.as_object() {
        if let Some(val) = obj.get(hash_name) {
            if let Some(p) = val
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| non_empty_str(&val["path"]))
            {
                return Some(p.to_string());
            }
        }
    }
    None
}

pub(crate) fn read_session_cwd(session_dir: &Path) -> Option<String> {
    for cand in [
        session_dir.join("session-meta").join("state.json"),
        session_dir.join("state.json"),
        session_dir.join("metadata.json"),
        session_dir.join("session-meta").join("meta.json"),
        session_dir.join("session-meta").join("session.json"),
    ] {
        if let Ok(raw) = std::fs::read_to_string(&cand) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(c) = non_empty_str(&v["custom"]["cwd"])
                    .or_else(|| non_empty_str(&v["cwd"]))
                    .or_else(|| non_empty_str(&v["workDir"]))
                    .or_else(|| non_empty_str(&v["work_dir"]))
                    .or_else(|| non_empty_str(&v["workingDirectory"]))
                {
                    return Some(c.to_string());
                }
            }
        }
    }
    resolve_work_dir_from_kimi_json(session_dir)
}

fn read_session_title(session_dir: &Path) -> Option<String> {
    for cand in [
        session_dir.join("session-meta").join("state.json"),
        session_dir.join("state.json"),
        session_dir.join("metadata.json"),
        session_dir.join("session-meta").join("meta.json"),
        session_dir.join("session-meta").join("session.json"),
    ] {
        if let Ok(raw) = std::fs::read_to_string(&cand) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(t) = non_empty_str(&v["custom"]["title"])
                    .or_else(|| non_empty_str(&v["custom_title"]))
                    .or_else(|| non_empty_str(&v["customTitle"]))
                    .or_else(|| non_empty_str(&v["title"]))
                    .or_else(|| non_empty_str(&v["name"]))
                {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn main_wire_file(session_dir: &Path) -> Option<PathBuf> {
    let v2 = session_dir.join("agents").join("main").join("wire.jsonl");
    if v2.is_file() {
        return Some(v2);
    }
    let legacy = session_dir.join("wire.jsonl");
    if legacy.is_file() {
        return Some(legacy);
    }
    None
}

pub(crate) fn find_session_dir_in(root: &Path, external_id: &str) -> Option<PathBuf> {
    let direct = root.join(external_id);
    if std::fs::symlink_metadata(&direct).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
        && main_wire_file(&direct).is_some()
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
        if std::fs::symlink_metadata(&cand).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && main_wire_file(&cand).is_some()
        {
            return Some(cand);
        }
    }
    None
}

/// Strictly honors `data_dir` when provided (never falls back to global roots when isolated).
pub(crate) fn find_session_wire(external_id: &str, data_dir: Option<&Path>) -> Option<PathBuf> {
    if !is_safe_session_id(external_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        let sdir = find_session_dir_in(&dir.join("sessions"), external_id)?;
        return main_wire_file(&sdir);
    }
    let candidates: Vec<PathBuf> = kimi_session_roots()
        .into_iter()
        .filter_map(|root| find_session_dir_in(&root, external_id))
        .filter_map(|sdir| main_wire_file(&sdir))
        .collect();
    crate::history::newest_matching_file(candidates)
}

pub(crate) fn session_exists(external_id: &str, data_dir: Option<&Path>) -> bool {
    find_session_wire(external_id, data_dir).is_some()
}

fn extract_content_text(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|p| {
                if p["type"].as_str() == Some("text") {
                    p["text"].as_str()
                } else {
                    p.as_str()
                }
            })
            .collect();
        return parts.join("\n");
    }
    String::new()
}

/// Extract the message object from a `context.append_message` event, supporting Kimi 2.10.1's
/// top-level `v["message"]` as well as legacy `v["payload"]["message"]` / `v["payload"]`.
fn append_message_obj(v: &Value) -> &Value {
    if v["message"].is_object() {
        &v["message"]
    } else if v["payload"]["message"].is_object() {
        &v["payload"]["message"]
    } else {
        &v["payload"]
    }
}

fn scan_wire_preview(wire: &Path) -> (String, u64) {
    let Ok(text) = std::fs::read_to_string(wire) else {
        return (String::new(), 0);
    };
    let mut first = String::new();
    let mut count = 0u64;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let t = v["type"].as_str().unwrap_or("");
        let user_text = if t == "context.append_message" {
            let msg = append_message_obj(&v);
            if msg["role"].as_str() == Some("user") {
                extract_content_text(&msg["content"])
            } else {
                String::new()
            }
        } else if v["message"]["type"].as_str() == Some("TurnBegin") {
            extract_content_text(&v["message"]["payload"]["user_input"])
        } else {
            String::new()
        };
        let trimmed = user_text.trim();
        if !trimmed.is_empty() {
            count += 1;
            if first.is_empty() {
                first = truncate(trimmed, 100);
            }
        }
    }
    (first, count)
}

pub(crate) fn session_dir_from_wire(wire: &Path) -> Option<PathBuf> {
    let parent = wire.parent()?;
    if parent.file_name().and_then(|s| s.to_str()) == Some("main") {
        let gp = parent.parent()?;
        if gp.file_name().and_then(|s| s.to_str()) == Some("agents") {
            return gp.parent().map(Path::to_path_buf);
        }
    }
    Some(parent.to_path_buf())
}

fn kimi_index_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in kimi_session_roots() {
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
            let p = entry.path();
            if let Some(w) = main_wire_file(&p) {
                out.push(w);
            } else if let Ok(sub_rd) = std::fs::read_dir(&p) {
                for sub in sub_rd.flatten() {
                    let Ok(sft) = sub.file_type() else {
                        continue;
                    };
                    if sft.is_symlink() || !sft.is_dir() {
                        continue;
                    }
                    if let Some(w) = main_wire_file(&sub.path()) {
                        out.push(w);
                    }
                }
            }
        }
    }
    out
}

fn scan_kimi_entry(wire: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let sdir = session_dir_from_wire(wire)?;
    let id = sdir.file_name()?.to_str()?.to_string();
    if !is_safe_session_id(&id) {
        return None;
    }
    let updated_at = mtime_ms(wire).unwrap_or(mtime);
    let cwd = read_session_cwd(&sdir).unwrap_or_default();
    let (first_msg, ucnt) = scan_wire_preview(wire);
    let title = read_session_title(&sdir)
        .map(|t| truncate(&t, 100))
        .unwrap_or(first_msg);
    let agent = AgentId::builtin(super::ID);
    Some(HistoryEntry {
        agent: Some(agent.clone()),
        tool: agent.legacy_tool_fallback(),
        id,
        cwd,
        title,
        updated_at,
        message_count: Some(ucnt),
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: ucnt == 0,
    })
}

pub(crate) fn scan_kimi_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, kimi_index_files(), index, since_ms, scan_kimi_entry)
}

pub(crate) fn read_wire_events(
    wire: &Path,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let text = std::fs::read_to_string(wire)?;
    let mut evs = Vec::new();
    let mut seg = 0u64;

    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let t = v["type"].as_str().unwrap_or("");
        if t == "context.append_message" {
            let msg = append_message_obj(&v);
            match msg["role"].as_str().unwrap_or("") {
                "user" => {
                    let body = extract_content_text(&msg["content"]);
                    if !body.trim().is_empty() {
                        evs.push(EventBody::UserMessage {
                            text: body.trim().to_string(),
                            images: vec![],
                            origin: None,
                        });
                    }
                }
                "assistant" => {
                    if let Some(arr) = msg["content"].as_array() {
                        for part in arr {
                            match part["type"].as_str().unwrap_or("") {
                                "think" | "thinking" | "reasoning" => {
                                    if part["hidden"].as_bool() == Some(true) {
                                        continue;
                                    }
                                    let txt = non_empty_str(&part["think"])
                                        .or_else(|| non_empty_str(&part["text"]))
                                        .unwrap_or("");
                                    if !txt.is_empty() {
                                        seg += 1;
                                        evs.push(EventBody::Thinking {
                                            id: format!("kimi-h-{seg}"),
                                            text: txt.to_string(),
                                        });
                                    }
                                }
                                "text" => {
                                    if let Some(txt) = non_empty_str(&part["text"]) {
                                        seg += 1;
                                        evs.push(EventBody::AssistantText {
                                            id: format!("kimi-h-{seg}"),
                                            text: txt.to_string(),
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    } else if let Some(s) = non_empty_str(&msg["content"]) {
                        seg += 1;
                        evs.push(EventBody::AssistantText {
                            id: format!("kimi-h-{seg}"),
                            text: s.to_string(),
                        });
                    }
                    let tcs = msg["toolCalls"]
                        .as_array()
                        .or_else(|| msg["tool_calls"].as_array());
                    for tc in tcs.into_iter().flatten() {
                        let cid = tc["id"].as_str().unwrap_or("").to_string();
                        let name = non_empty_str(&tc["function"]["name"])
                            .or_else(|| non_empty_str(&tc["name"]))
                            .unwrap_or("tool")
                            .to_string();
                        let raw_args = if !tc["function"]["arguments"].is_null() {
                            &tc["function"]["arguments"]
                        } else {
                            &tc["arguments"]
                        };
                        let input = raw_args
                            .as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or_else(|| {
                                if raw_args.is_null() {
                                    json!({})
                                } else {
                                    raw_args.clone()
                                }
                            });
                        evs.push(EventBody::ToolCall {
                            id: cid,
                            title: name.clone(),
                            name,
                            input,
                            diffs: vec![],
                        });
                    }
                }
                "tool" => {
                    let cid = non_empty_str(&msg["toolCallId"])
                        .or_else(|| non_empty_str(&msg["tool_call_id"]))
                        .unwrap_or("")
                        .to_string();
                    let output = truncate(&extract_content_text(&msg["content"]), 65536);
                    let is_error = msg["isError"]
                        .as_bool()
                        .or_else(|| msg["is_error"].as_bool())
                        .unwrap_or(false);
                    evs.push(EventBody::ToolResult {
                        id: cid,
                        output,
                        is_error,
                    });
                }
                _ => {}
            }
        } else if let Some(mtype) = v["message"]["type"].as_str() {
            let p = &v["message"]["payload"];
            match mtype {
                "TurnBegin" => {
                    let body = extract_content_text(&p["user_input"]);
                    if !body.trim().is_empty() {
                        evs.push(EventBody::UserMessage {
                            text: body.trim().to_string(),
                            images: vec![],
                            origin: None,
                        });
                    }
                }
                "ContentPart" => {
                    if p["type"].as_str() == Some("think") {
                        if p["hidden"].as_bool() != Some(true) {
                            if let Some(txt) = non_empty_str(&p["think"]) {
                                seg += 1;
                                evs.push(EventBody::Thinking {
                                    id: format!("kimi-h-{seg}"),
                                    text: txt.to_string(),
                                });
                            }
                        }
                    } else if let Some(txt) = non_empty_str(&p["text"]) {
                        seg += 1;
                        evs.push(EventBody::AssistantText {
                            id: format!("kimi-h-{seg}"),
                            text: txt.to_string(),
                        });
                    }
                }
                _ => {}
            }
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
    let path = find_session_wire(external_id, data_dir)
        .ok_or_else(|| session_not_found("Kimi Code", external_id))?;
    let size = std::fs::metadata(&path).ok().map(|m| m.len());
    let (evs, truncated) = read_wire_events(&path, max_events)?;
    Ok((evs, truncated, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kimi_v2_top_level_message_camel_case_and_state_json() {
        let tmp = tempfile::tempdir().unwrap();
        let sdir = tmp.path().join("sess-v2");
        std::fs::create_dir_all(sdir.join("session-meta")).unwrap();
        std::fs::create_dir_all(sdir.join("agents/main")).unwrap();
        std::fs::write(
            sdir.join("session-meta/state.json"),
            r#"{"custom":{"cwd":"/repo/demo","title":"V2 Title"}}"#,
        )
        .unwrap();
        let wire = sdir.join("agents/main/wire.jsonl");
        std::fs::write(
            &wire,
            [
                r#"{"type":"context.append_message","message":{"role":"user","content":"Hello v2"}}"#,
                r#"{"type":"context.append_message","message":{"role":"assistant","content":[{"type":"think","think":"hidden","hidden":true},{"type":"think","think":"visible"},{"type":"text","text":"Running tool"}],"toolCalls":[{"id":"c1","name":"shell","arguments":"{\"cmd\":\"ls\"}"}]}}"#,
                r#"{"type":"context.append_message","message":{"role":"tool","toolCallId":"c1","content":"ok","isError":false}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        assert_eq!(read_session_cwd(&sdir).as_deref(), Some("/repo/demo"));
        assert_eq!(read_session_title(&sdir).as_deref(), Some("V2 Title"));
        let (preview, ucnt) = scan_wire_preview(&wire);
        assert_eq!(preview, "Hello v2");
        assert_eq!(ucnt, 1);
        let (evs, _) = read_wire_events(&wire, None).unwrap();
        assert_eq!(evs.len(), 5); // user, visible thinking, text, tool call, tool result
    }

    #[test]
    fn resolves_legacy_md5_work_dir_from_kimi_json_and_custom_title() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".kimi");
        let work_path = "/workspace/legacy-project";
        let hash = format!("{:x}", md5::compute(work_path.as_bytes()));
        let sdir = root.join("sessions").join(&hash).join("sess-legacy");
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(
            root.join("kimi.json"),
            serde_json::json!({ "work_dirs": [{ "path": work_path }] }).to_string(),
        )
        .unwrap();
        std::fs::write(sdir.join("state.json"), r#"{"custom_title":"Legacy Custom"}"#).unwrap();

        assert_eq!(read_session_cwd(&sdir).as_deref(), Some(work_path));
        assert_eq!(read_session_title(&sdir).as_deref(), Some("Legacy Custom"));
    }
}
