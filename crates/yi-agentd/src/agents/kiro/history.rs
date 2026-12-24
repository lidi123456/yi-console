//! Kiro local session JSON scanning, CLI listing, and terminal lock-file discovery.

use crate::history::{mtime_ms, scan_indexed_files, TermCandidate};
use crate::store::CachedHistoryRow;
use crate::util::{parse_iso, truncate};
use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::*;

pub(crate) fn find_kiro_file(id: &str) -> Option<PathBuf> {
    if !crate::agents::common::is_safe_session_id(id) {
        return None;
    }
    let p = kiro_cli_dir().join(format!("{id}.jsonl"));
    p.is_file().then_some(p)
}

/// Kiro sessions whose .lock names one of `pids`
pub fn kiro_term_candidates(pids: &std::collections::HashSet<u32>) -> Vec<TermCandidate> {
    let dir = kiro_cli_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    rd.filter_map(|e| {
        let p = e.ok()?.path();
        if p.extension()? != "lock" {
            return None;
        }
        let id = p.file_stem()?.to_str()?.to_string();
        let lock: Value = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
        let pid = lock["pid"].as_u64()? as u32;
        if !pids.contains(&pid) {
            return None;
        }
        let meta: Value = std::fs::read_to_string(dir.join(format!("{id}.json")))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let log = dir.join(format!("{id}.jsonl"));
        Some(TermCandidate {
            cwd: meta["cwd"].as_str().unwrap_or("").trim_start_matches(r"\\?\").to_string(),
            started: lock["started_at"].as_str().and_then(parse_iso)?,
            pid: Some(pid),
            updated: mtime_ms(&log).or_else(|| mtime_ms(&p))?,
            id,
        })
    })
    .collect()
}


pub(crate) fn kiro_cli_dir() -> PathBuf {
    crate::paths::home().join(".kiro").join("sessions").join("cli")
}

#[derive(Deserialize)]
struct KiroMetaJson {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

fn kiro_json_files() -> Vec<PathBuf> {
    let dir = kiro_cli_dir();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json") && p.is_file())
        .collect()
}

fn scan_kiro_json(p: &Path, mtime: i64, _size: u64) -> Option<HistoryEntry> {
    let bytes = std::fs::read(p).ok()?;
    let meta: KiroMetaJson = serde_json::from_slice(&bytes).ok()?;
    let stem = p.file_stem()?.to_str()?.to_string();
    let id = meta
        .session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(stem);
    let cwd = meta
        .cwd
        .unwrap_or_default()
        .trim_start_matches(r"\\?\")
        .to_string();
    let title_raw = meta.title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let log_path = p.with_extension("jsonl");
    let log_size = std::fs::metadata(&log_path).ok().map(|m| m.len());
    if title_raw.is_none() && log_size.unwrap_or(0) == 0 {
        return None;
    }
    let updated_at = meta
        .updated_at
        .as_deref()
        .and_then(parse_iso)
        .or_else(|| meta.created_at.as_deref().and_then(parse_iso))
        .unwrap_or(mtime);
    Some(HistoryEntry {
        agent: Some(AgentId::builtin(super::ID)),
        tool: ToolKind::Kiro,
        id,
        cwd,
        title: truncate(&title_raw.unwrap_or_default(), 100),
        updated_at,
        message_count: None,
        readable: false,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: log_size,
        noise: false,
    })
}

pub(crate) fn scan_kiro_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(
        &agent,
        kiro_json_files(),
        index,
        since_ms,
        scan_kiro_json,
    )
}

pub(crate) async fn list_kiro(program: &Path) -> Result<Vec<HistoryEntry>> {
    let mut cmd: tokio::process::Command = crate::adapters::std_command(
        program,
        &[
            "chat".into(),
            "--list-sessions".into(),
            "--all-cwds".into(),
            "-f".into(),
            "json".into(),
        ],
    )
    .into();
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(20), crate::proctree::output(cmd)).await??;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    let mut res = vec![];
    for group in v.as_array().into_iter().flatten() {
        let cwd = group["cwd"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches(r"\\?\")
            .to_string();
        for s in group["sessions"].as_array().into_iter().flatten() {
            res.push(HistoryEntry {
                agent: Some(AgentId::builtin(super::ID)),
                tool: ToolKind::Kiro,
                id: s["sessionId"].as_str().unwrap_or("").to_string(),
                cwd: cwd.clone(),
                title: truncate(s["title"].as_str().unwrap_or(""), 100),
                updated_at: s["updatedAt"].as_str().and_then(parse_iso).unwrap_or(0),
                message_count: s["messageCount"].as_u64(),
                readable: false,
                imported_session_id: None,
                project_root: None,
                branch: None,
                file_size: None,
                noise: false,
            });
        }
    }
    Ok(res)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_kiro_file_rejects_unsafe_paths() {
        for id in ["", "../x", "a/b", "a\\b", ".."] {
            assert!(find_kiro_file(id).is_none(), "{id}");
        }
    }

    #[test]
    fn kiro_json_direct_scan_skips_empty_and_strips_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let valid_json = dir.path().join("kiro-1.json");
        let valid_log = dir.path().join("kiro-1.jsonl");
        std::fs::write(
            &valid_json,
            r#"{"session_id":"kiro-1","cwd":"\\\\?\\D:\\code\\proj","title":"Investigate issue","updated_at":"2026-11-01T10:00:00Z","session_state":{"huge":[1,2,3]}}"#,
        )
        .unwrap();
        std::fs::write(&valid_log, "line\n").unwrap();
        let e = scan_kiro_json(&valid_json, 0, 0).unwrap();
        assert_eq!(e.id, "kiro-1");
        assert_eq!(e.cwd, r"D:\code\proj");
        assert_eq!(e.title, "Investigate issue");
        assert_eq!(e.file_size, Some(5));

        let empty_json = dir.path().join("kiro-empty.json");
        std::fs::write(
            &empty_json,
            r#"{"session_id":"kiro-empty","cwd":"/tmp/probe","title":null,"updated_at":"2026-11-01T10:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("kiro-empty.jsonl"), "").unwrap();
        assert!(scan_kiro_json(&empty_json, 0, 0).is_none());
    }
}
