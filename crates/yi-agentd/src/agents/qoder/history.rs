//! Qoder local history scanning and offline reading (project-directory JSONL format).

use crate::agents::common::projects_jsonl::{read_project_jsonl_limited, scan_project_jsonl_fast};
use crate::history::{
    jsonl_files, lookup_cached_path, newest_matching_file, remember_path, scan_indexed_files,
};
use crate::store::CachedHistoryRow;
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::{AgentId, EventBody, HistoryEntry};

pub(crate) fn qoder_root() -> PathBuf {
    std::env::var("QODER_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::paths::home().join(".qoder"))
        .join("projects")
}

/// All Qoder projects directories (host default plus every managed account's `QODER_CONFIG_DIR`)
pub(crate) fn qoder_roots() -> Vec<PathBuf> {
    let mut roots = vec![qoder_root()];
    let acct_dir = crate::paths::base_dir().join("accounts").join("qoder");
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

fn qoder_files() -> Vec<PathBuf> {
    qoder_roots().into_iter().flat_map(|r| jsonl_files(&r)).collect()
}

pub(crate) fn find_qoder_file(id: &str) -> Option<PathBuf> {
    if let Some(p) = lookup_cached_path(super::ID, id) {
        return Some(p);
    }
    let p = newest_matching_file(
        qoder_files()
            .into_iter()
            .filter(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id)),
    )?;
    remember_path(super::ID, id, &p);
    Some(p)
}

pub(crate) fn scan_qoder_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let agent = AgentId::builtin(super::ID);
    scan_indexed_files(&agent, qoder_files(), index, since_ms, |p, mt, sz| {
        scan_project_jsonl_fast(&agent, p, mt, sz)
    })
}

pub(crate) fn read_qoder_limited(p: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    read_project_jsonl_limited(p, max_events)
}
