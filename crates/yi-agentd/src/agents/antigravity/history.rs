//! Antigravity local transcript discovery helpers.

use std::path::{Path, PathBuf};

pub(crate) fn antigravity_brain_root() -> PathBuf {
    crate::paths::home()
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
}

/// One transcript file per Antigravity brain conversation directory (preferring `transcript.jsonl`, falling back to `transcript_full.jsonl`).
pub(crate) fn antigravity_transcript_files(root: &Path, since_ms: i64) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return vec![];
    };
    let mut out = vec![];
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(conv_id) = dir.file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let logs_dir = dir.join(".system_generated").join("logs");
        let compact = logs_dir.join("transcript.jsonl");
        let full = logs_dir.join("transcript_full.jsonl");
        let path = if compact.is_file() {
            compact
        } else if full.is_file() {
            full
        } else {
            continue;
        };
        if since_ms > 0 {
            let keep = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64 >= since_ms)
                .unwrap_or(true);
            if !keep {
                continue;
            }
        }
        out.push((conv_id.to_string(), path));
    }
    out
}
