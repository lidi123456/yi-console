//! xAI Grok Build CLI local `usage.json` statistics collector.
//!
//! Reads `<grok_home>/sessions/<encoded-cwd>/<session-id>/usage.json` across the host
//! `$GROK_HOME` / `~/.grok` and all isolated account profile homes.

use crate::agents::common::non_empty_str;
use crate::stats::{
    cached_with_sid, resolve_project_cwd, usage_tokens, LocalUsageBatch, LocalUsageContext,
    ParsedFile, Rec,
};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::dialect::parse_grok_usage_object;
use super::history::{grok_session_roots, read_summary_meta};

/// Parse one Grok `usage.json` file into `ParsedFile` usage records.
/// `default_sid_and_meta` encodes `"{session_id}\0{cwd}\0{fallback_model}\0{fallback_ts}"`.
pub(crate) fn parse_grok_usage_file(text: &str, default_sid_and_meta: &str) -> ParsedFile {
    let mut parts = default_sid_and_meta.splitn(4, '\0');
    let default_sid = parts.next().unwrap_or("");
    let cwd = parts.next().unwrap_or("").to_string();
    let fallback_model = parts.next().unwrap_or("");
    let fallback_ts = parts.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);

    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return ParsedFile {
            cwd,
            session_id: default_sid.to_string(),
            recs: vec![],
            child_conv_ids: vec![],
        };
    };

    let session_id = non_empty_str(&v["sessionId"])
        .unwrap_or(default_sid)
        .to_string();
    let file_ts = non_empty_str(&v["updatedAt"])
        .and_then(parse_iso)
        .unwrap_or(fallback_ts);

    let mut recs = Vec::new();
    let turns = v["turns"].as_array();
    if let Some(turns) = turns.filter(|t| !t.is_empty()) {
        for turn in turns {
            let turn_num = turn["turnNumber"].as_u64().unwrap_or(0);
            let ts = non_empty_str(&turn["endedAt"])
                .and_then(parse_iso)
                .unwrap_or(file_ts);
            if ts <= 0 {
                continue;
            }
            if let Some(by_model) = turn["modelUsage"].as_object().filter(|m| !m.is_empty()) {
                let mut entries: Vec<(&String, &Value)> = by_model.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                let mut emitted_msg = false;
                for (model_id, row) in entries {
                    let Some(usage) = parse_grok_usage_object(row) else {
                        continue;
                    };
                    if usage_tokens(&usage) == 0 && usage.cost_usd <= 0.0 {
                        continue;
                    }
                    let is_message = !emitted_msg;
                    emitted_msg = true;
                    recs.push(Rec {
                        ts,
                        model: model_id.clone(),
                        usage,
                        key: Some(format!("grok:{session_id}:t{turn_num}:{model_id}")),
                        is_message,
                    });
                }
            } else if let Some(usage) = parse_grok_usage_object(turn) {
                if usage_tokens(&usage) > 0 || usage.cost_usd > 0.0 {
                    let model = non_empty_str(&turn["primaryModelId"])
                        .unwrap_or(fallback_model)
                        .to_string();
                    recs.push(Rec {
                        ts,
                        model,
                        usage,
                        key: Some(format!("grok:{session_id}:t{turn_num}")),
                        is_message: true,
                    });
                }
            }
        }
    } else if file_ts > 0 {
        let sess = &v["session"];
        if let Some(usage) = parse_grok_usage_object(sess) {
            if usage_tokens(&usage) > 0 || usage.cost_usd > 0.0 {
                let model = non_empty_str(&sess["primaryModelId"])
                    .unwrap_or(fallback_model)
                    .to_string();
                recs.push(Rec {
                    ts: file_ts,
                    model,
                    usage,
                    key: Some(format!("grok:{session_id}:session")),
                    is_message: true,
                });
            }
        }
    }

    ParsedFile {
        cwd,
        session_id,
        recs,
        child_conv_ids: vec![],
    }
}

fn collect_usage_files(root: &Path, out: &mut Vec<PathBuf>) {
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
        let direct = ws.path().join("usage.json");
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
            let f = sess.path().join("usage.json");
            if f.is_file() {
                out.push(f);
            }
        }
    }
}

fn collect_local_usage_from_roots(
    roots: &[PathBuf],
    ctx: &LocalUsageContext<'_>,
) -> LocalUsageBatch {
    let mut files = Vec::new();
    for root in roots {
        collect_usage_files(root, &mut files);
    }
    if ctx.since_ms > 0 {
        files.retain(|p| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64 >= ctx.since_ms)
                .unwrap_or(true)
        });
    }
    let mut items = Vec::new();
    for f in files {
        let Some(sdir) = f.parent() else {
            continue;
        };
        let dir_sid = sdir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let meta = read_summary_meta(sdir);
        // Parent sessions already fold completed subagent usage into the parent's `usage.json`
        // via `UsageLedger::record_subagent`; skip subagent session files to avoid double counting.
        if meta.is_subagent {
            continue;
        }
        let sid = meta.id.as_deref().unwrap_or(dir_sid);
        let cwd = meta.cwd.as_deref().unwrap_or("");
        let model = meta.model.as_deref().unwrap_or("");
        let fallback_ts = meta.updated_ms.unwrap_or(0);
        let hint = format!("{sid}\0{cwd}\0{model}\0{fallback_ts}");
        let pf = cached_with_sid(&f, &hint, parse_grok_usage_file);
        // Prefer freshly read `summary.json` metadata over the cached `usage.json` parse so
        // `summary.json` updates (e.g. cwd/id written after `usage.json`) are reflected immediately.
        let effective_cwd = meta
            .cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&pf.cwd);
        let effective_sid = meta
            .id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&pf.session_id)
            .to_string();
        let proj_cwd = resolve_project_cwd(effective_cwd, ctx.wt_map);
        for r in &pf.recs {
            items.push((r.clone(), proj_cwd.clone(), effective_sid.clone()));
        }
    }
    LocalUsageBatch {
        items,
        partial_first_ts: HashMap::new(),
    }
}

pub(crate) fn collect_local_usage(ctx: &LocalUsageContext<'_>) -> Option<LocalUsageBatch> {
    let roots = grok_session_roots();
    if roots.is_empty() {
        return None;
    }
    Some(collect_local_usage_from_roots(&roots, ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_grok_usage_file_normalizes_turns_and_multi_model_rows() {
        let raw = r#"{
            "sessionId": "sess-1",
            "updatedAt": "2026-12-18T03:00:00Z",
            "turns": [
                {
                    "turnNumber": 1,
                    "endedAt": "2026-12-18T02:00:00Z",
                    "inputTokens": 2000,
                    "outputTokens": 400,
                    "cachedReadTokens": 1200,
                    "cacheCreationTokens": 200,
                    "costUsdTicks": 500000000,
                    "primaryModelId": "grok-4",
                    "modelUsage": {
                        "grok-4": {
                            "inputTokens": 1500,
                            "outputTokens": 300,
                            "cachedReadTokens": 1000,
                            "cacheCreationTokens": 100,
                            "costUsdTicks": 400000000
                        },
                        "grok-4-fast": {
                            "inputTokens": 500,
                            "outputTokens": 100,
                            "cachedReadTokens": 200,
                            "cacheCreationTokens": 100,
                            "costUsdTicks": 100000000
                        }
                    }
                }
            ]
        }"#;
        let pf = parse_grok_usage_file(raw, "sess-1\0/repo\0grok-4\00");
        assert_eq!(pf.cwd, "/repo");
        assert_eq!(pf.recs.len(), 2);
        // Sorted by model id: grok-4, grok-4-fast
        assert_eq!(pf.recs[0].model, "grok-4");
        assert_eq!(pf.recs[0].usage.input_tokens, 400);
        assert_eq!(pf.recs[0].usage.cache_read_tokens, 1000);
        assert_eq!(pf.recs[0].usage.cache_write_tokens, 100);
        assert_eq!(pf.recs[0].usage.output_tokens, 300);
        assert!((pf.recs[0].usage.cost_usd - 0.04).abs() < 1e-9);
        assert!(pf.recs[0].is_message);

        assert_eq!(pf.recs[1].model, "grok-4-fast");
        assert_eq!(pf.recs[1].usage.input_tokens, 200);
        assert!(!pf.recs[1].is_message);
    }

    #[test]
    fn collect_local_usage_skips_subagents_and_uses_fresh_summary_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("-repo");
        let parent_dir = ws.join("parent-1");
        let sub_dir = ws.join("sub-1");
        let fork_dir = ws.join("sub-fork-1");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::create_dir_all(&fork_dir).unwrap();

        let usage_body = r#"{
            "sessionId": "parent-1",
            "updatedAt": "2026-12-18T03:00:00Z",
            "turns": [{
                "turnNumber": 1,
                "endedAt": "2026-12-18T02:00:00Z",
                "inputTokens": 1000,
                "outputTokens": 200,
                "cachedReadTokens": 0,
                "cacheCreationTokens": 0,
                "costUsdTicks": 100000000,
                "primaryModelId": "grok-4"
            }]
        }"#;
        std::fs::write(parent_dir.join("usage.json"), usage_body).unwrap();
        std::fs::write(sub_dir.join("usage.json"), usage_body).unwrap();
        std::fs::write(fork_dir.join("usage.json"), usage_body).unwrap();

        std::fs::write(
            parent_dir.join("summary.json"),
            r#"{"info":{"id":"parent-1","cwd":"/repo/v1"},"current_model_id":"grok-4"}"#,
        )
        .unwrap();
        std::fs::write(
            sub_dir.join("summary.json"),
            r#"{"info":{"id":"sub-1","cwd":"/repo/v1"},"session_kind":"subagent","current_model_id":"grok-4"}"#,
        )
        .unwrap();
        std::fs::write(
            fork_dir.join("summary.json"),
            r#"{"info":{"id":"sub-fork-1","cwd":"/repo/v1"},"session_kind":"subagent_fork","current_model_id":"grok-4"}"#,
        )
        .unwrap();

        let store = crate::store::Store::open_memory().unwrap();
        let wt_map = HashMap::new();
        let ctx = LocalUsageContext {
            store: &store,
            since_ms: 0,
            until_ms: None,
            wt_map: &wt_map,
        };
        let batch1 = collect_local_usage_from_roots(&[tmp.path().to_path_buf()], &ctx);
        assert_eq!(batch1.items.len(), 1);
        assert_eq!(batch1.items[0].1, "/repo/v1");
        assert_eq!(batch1.items[0].2, "parent-1");

        // Update summary.json cwd without touching usage.json; fresh metadata must win over cached parse.
        std::fs::write(
            parent_dir.join("summary.json"),
            r#"{"info":{"id":"parent-1","cwd":"/repo/v2"},"current_model_id":"grok-4"}"#,
        )
        .unwrap();
        let batch2 = collect_local_usage_from_roots(&[tmp.path().to_path_buf()], &ctx);
        assert_eq!(batch2.items.len(), 1);
        assert_eq!(batch2.items[0].1, "/repo/v2");
    }
}
