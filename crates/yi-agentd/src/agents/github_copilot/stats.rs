//! GitHub Copilot CLI local session event log usage parser (`session-state/<id>/events.jsonl`).

use crate::stats::{
    cached_with_sid, normalize_cwd, resolve_project_cwd, u, usage_tokens, LocalUsageBatch,
    LocalUsageContext, ParsedFile, Rec,
};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::Usage;

fn read_workspace_cwd(session_dir: &Path) -> String {
    let ws = session_dir.join("workspace.yaml");
    let Ok(text) = std::fs::read_to_string(ws) else {
        return String::new();
    };
    super::history::parse_workspace_yaml(&text)
        .cwd
        .unwrap_or_default()
}

/// Extract per-message token usage map keyed by event `id` for in-session incremental diffing.
#[cfg(test)]
pub(crate) fn session_usage(text: &str) -> HashMap<String, Usage> {
    let mut out = HashMap::new();
    for (idx, line) in text.lines().enumerate() {
        if !line.contains("\"assistant.usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"].as_str() != Some("assistant.usage") {
            continue;
        }
        let d = &v["data"];
        let usage = Usage {
            input_tokens: u(&d["inputTokens"]).max(u(&d["input_tokens"])),
            output_tokens: u(&d["outputTokens"]).max(u(&d["output_tokens"])),
            cache_read_tokens: u(&d["cacheReadTokens"]).max(u(&d["cache_read_tokens"])),
            cache_write_tokens: u(&d["cacheWriteTokens"]).max(u(&d["cache_write_tokens"])),
            cost_usd: 0.0,
            credits: d["cost"].as_f64().unwrap_or(0.0),
        };
        if usage_tokens(&usage) == 0 && usage.credits <= 0.0 {
            continue;
        }
        let key = v["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("line:{idx}"));
        out.insert(key, usage);
    }
    out
}

/// Extract the latest context utilization percentage (0..=100) from `session.usage_info` events.
#[cfg(test)]
pub(crate) fn latest_context_percent(text: &str) -> Option<f64> {
    for line in text.lines().rev() {
        if !line.contains("\"session.usage_info\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"].as_str() != Some("session.usage_info") {
            continue;
        }
        let d = &v["data"];
        let limit = d["tokenLimit"]
            .as_f64()
            .or_else(|| d["token_limit"].as_f64())
            .unwrap_or(0.0);
        let cur = d["currentTokens"]
            .as_f64()
            .or_else(|| d["current_tokens"].as_f64())
            .unwrap_or(0.0);
        if limit > 0.0 {
            return Some((cur / limit * 100.0).clamp(0.0, 100.0));
        }
    }
    None
}

/// Parse one Copilot `events.jsonl` file into usage records.
pub(crate) fn parse_copilot_events(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = Vec::new();
    let mut cwd = String::new();
    let session_id = default_sid.to_string();
    for (idx, line) in text.lines().enumerate() {
        let is_usage = line.contains("\"assistant.usage\"");
        let is_start = cwd.is_empty() && line.contains("\"session.start\"");
        if !is_usage && !is_start {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = v["type"].as_str().unwrap_or("");
        if kind == "session.start" {
            if let Some(c) = v["data"]["cwd"]
                .as_str()
                .or_else(|| v["data"]["workingDirectory"].as_str())
                .filter(|s| !s.is_empty())
            {
                cwd = c.to_string();
            }
            continue;
        }
        if kind != "assistant.usage" {
            continue;
        }
        let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) else {
            continue;
        };
        let d = &v["data"];
        let usage = Usage {
            input_tokens: u(&d["inputTokens"]).max(u(&d["input_tokens"])),
            output_tokens: u(&d["outputTokens"]).max(u(&d["output_tokens"])),
            cache_read_tokens: u(&d["cacheReadTokens"]).max(u(&d["cache_read_tokens"])),
            cache_write_tokens: u(&d["cacheWriteTokens"]).max(u(&d["cache_write_tokens"])),
            cost_usd: 0.0,
            credits: d["cost"].as_f64().unwrap_or(0.0),
        };
        if usage_tokens(&usage) == 0 && usage.credits <= 0.0 {
            continue;
        }
        let model = d["model"].as_str().unwrap_or("").to_string();
        let key = v["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|id| format!("ghcp:{session_id}:{id}"))
            .or_else(|| Some(format!("ghcp:{session_id}:{idx}")));
        recs.push(Rec {
            ts,
            model,
            usage,
            key,
            is_message: true,
        });
    }
    ParsedFile {
        cwd,
        session_id,
        recs,
        child_conv_ids: vec![],
    }
}

fn collect_event_files(roots: &[PathBuf]) -> Vec<(String, PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(rd) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let dir = entry.path();
            let sid = entry.file_name().to_string_lossy().to_string();
            let ev = dir.join("events.jsonl");
            if ev.is_file() {
                out.push((sid, dir, ev));
            }
        }
    }
    out
}

pub(crate) fn collect_usage(ctx: &LocalUsageContext<'_>) -> Option<LocalUsageBatch> {
    let roots = super::history::copilot_session_roots();
    let files = collect_event_files(&roots);
    if files.is_empty() {
        return None;
    }
    let mut items = Vec::new();
    for (sid, dir, ev_path) in files {
        if ctx.since_ms > 0 {
            if let Some(mt) = crate::history::mtime_ms(&ev_path) {
                if mt < ctx.since_ms {
                    continue;
                }
            }
        }
        let parsed = cached_with_sid(&ev_path, &sid, parse_copilot_events);
        if parsed.recs.is_empty() {
            continue;
        }
        let raw_cwd = if parsed.cwd.is_empty() {
            read_workspace_cwd(&dir)
        } else {
            parsed.cwd.clone()
        };
        let proj_cwd = resolve_project_cwd(&normalize_cwd(&raw_cwd), ctx.wt_map);
        for rec in &parsed.recs {
            if rec.ts < ctx.since_ms {
                continue;
            }
            if let Some(u) = ctx.until_ms {
                if rec.ts >= u {
                    continue;
                }
            }
            items.push((rec.clone(), proj_cwd.clone(), parsed.session_id.clone()));
        }
    }
    Some(LocalUsageBatch {
        items,
        partial_first_ts: HashMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_assistant_usage_and_context_info() {
        let log = [
            r#"{"type":"session.start","id":"e0","timestamp":"2026-12-16T10:00:00Z","data":{"cwd":"/repo/demo"}}"#,
            r#"{"type":"assistant.usage","id":"e1","timestamp":"2026-12-16T10:00:05Z","data":{"model":"claude-sonnet-4.5","inputTokens":1500,"outputTokens":300,"cacheReadTokens":800,"cacheWriteTokens":100,"cost":1.0}}"#,
            r#"{"type":"session.usage_info","id":"e2","timestamp":"2026-12-16T10:00:06Z","data":{"tokenLimit":200000,"currentTokens":50000,"messagesLength":4}}"#,
        ]
        .join("\n");
        let pf = parse_copilot_events(&log, "s-1");
        assert_eq!(pf.cwd, "/repo/demo");
        assert_eq!(pf.recs.len(), 1);
        assert_eq!(pf.recs[0].model, "claude-sonnet-4.5");
        assert_eq!(pf.recs[0].usage.input_tokens, 1500);
        assert_eq!(pf.recs[0].usage.output_tokens, 300);
        assert_eq!(pf.recs[0].usage.cache_read_tokens, 800);
        assert_eq!(pf.recs[0].usage.cache_write_tokens, 100);
        assert_eq!(latest_context_percent(&log), Some(25.0));
        assert_eq!(session_usage(&log).len(), 1);
    }
}
