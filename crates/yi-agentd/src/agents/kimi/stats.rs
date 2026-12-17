//! Kimi Code CLI local `wire.jsonl` usage collector (supports `~/.kimi-code` and legacy `~/.kimi`).

use crate::agents::common::non_empty_str;
use crate::stats::{
    cached_with_sid, normalize_cwd, resolve_project_cwd, u, usage_tokens, LocalUsageBatch,
    LocalUsageContext, ParsedFile, Rec,
};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::Usage;

fn extract_kimi_usage_obj(obj: &Value) -> Usage {
    let input = u(&obj["input_other"])
        .max(u(&obj["inputOther"]))
        .max(u(&obj["input_tokens"]))
        .max(u(&obj["inputTokens"]));
    let output = u(&obj["output"])
        .max(u(&obj["output_tokens"]))
        .max(u(&obj["outputTokens"]));
    let cache_read = u(&obj["input_cache_read"])
        .max(u(&obj["inputCacheRead"]))
        .max(u(&obj["cache_read_tokens"]))
        .max(u(&obj["cacheReadTokens"]));
    let cache_write = u(&obj["input_cache_creation"])
        .max(u(&obj["inputCacheCreation"]))
        .max(u(&obj["cache_write_tokens"]))
        .max(u(&obj["cacheWriteTokens"]));
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        cost_usd: obj["cost_usd"]
            .as_f64()
            .or_else(|| obj["costUsd"].as_f64())
            .unwrap_or(0.0),
        credits: 0.0,
    }
}

fn parse_ts_val(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64().filter(|&n| n > 0) {
        return Some(if n > 1_000_000_000_000 { n } else { n * 1000 });
    }
    if let Some(f) = v.as_f64().filter(|&f| f > 0.0 && f.is_finite()) {
        return Some(if f > 1e12 { f as i64 } else { (f * 1000.0) as i64 });
    }
    v.as_str().and_then(parse_iso)
}

fn parse_record_ts(v: &Value) -> Option<i64> {
    // Kimi 2.10.1 emits millisecond epoch in `"time"`; fall back to legacy timestamp fields.
    parse_ts_val(&v["time"])
        .or_else(|| parse_ts_val(&v["timestamp"]))
        .or_else(|| parse_ts_val(&v["ts"]))
        .or_else(|| parse_ts_val(&v["createdAt"]))
}

/// Extract per-record token usage map from one `wire.jsonl` for in-session incremental syncing.
pub(crate) fn session_usage(text: &str) -> HashMap<String, Usage> {
    let mut out = HashMap::new();
    for (idx, line) in text.lines().enumerate() {
        if !line.contains("\"usage.record\"") && !line.contains("\"token_usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let usage_val = if v["type"].as_str() == Some("usage.record") {
            if v["payload"]["usage"].is_object() {
                &v["payload"]["usage"]
            } else if v["data"]["usage"].is_object() {
                &v["data"]["usage"]
            } else {
                &v["usage"]
            }
        } else if v["message"]["payload"]["token_usage"].is_object() {
            &v["message"]["payload"]["token_usage"]
        } else if v["payload"]["token_usage"].is_object() {
            &v["payload"]["token_usage"]
        } else {
            continue;
        };
        if !usage_val.is_object() {
            continue;
        }
        let usage = extract_kimi_usage_obj(usage_val);
        if usage_tokens(&usage) == 0 {
            continue;
        }
        let key = non_empty_str(&v["id"])
            .map(str::to_string)
            .unwrap_or_else(|| format!("line:{idx}"));
        out.insert(key, usage);
    }
    out
}

/// Parse one Kimi `wire.jsonl` file into usage records.
/// `default_sid_and_agent` may encode `"{session_id}\0{agent_id}"` so main & subagent wire files
/// never collide on fallback dedup keys.
pub(crate) fn parse_kimi_wire(text: &str, default_sid_and_agent: &str) -> ParsedFile {
    let (default_sid, default_agent_id) = match default_sid_and_agent.split_once('\0') {
        Some((s, a)) => (s, a),
        None => (default_sid_and_agent, "main"),
    };
    let mut recs = Vec::new();
    let mut cwd = String::new();
    let mut session_id = default_sid.to_string();

    for (idx, line) in text.lines().enumerate() {
        let is_meta = line.contains("\"metadata\"") || line.contains("\"session_meta\"");
        let is_usage = line.contains("\"usage.record\"") || line.contains("\"token_usage\"");
        if !is_meta && !is_usage {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if is_meta {
            if cwd.is_empty() {
                if let Some(c) = non_empty_str(&v["payload"]["cwd"])
                    .or_else(|| non_empty_str(&v["cwd"]))
                    .or_else(|| non_empty_str(&v["work_dir"]))
                {
                    cwd = c.to_string();
                }
            }
            if let Some(s) = non_empty_str(&v["sessionId"]).or_else(|| non_empty_str(&v["session_id"])) {
                session_id = s.to_string();
            }
            if !is_usage {
                continue;
            }
        }
        let (usage_val, model, rec_agent) = if v["type"].as_str() == Some("usage.record") {
            let p = if v["payload"].is_object() {
                &v["payload"]
            } else if v["data"].is_object() {
                &v["data"]
            } else {
                &v
            };
            let m = p["model"].as_str().unwrap_or("").to_string();
            let ag = non_empty_str(&v["agentId"])
                .or_else(|| non_empty_str(&p["agentId"]))
                .unwrap_or(default_agent_id);
            (&p["usage"], m, ag)
        } else if v["message"]["payload"]["token_usage"].is_object() {
            (
                &v["message"]["payload"]["token_usage"],
                v["message"]["payload"]["model"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                default_agent_id,
            )
        } else if v["payload"]["token_usage"].is_object() {
            (
                &v["payload"]["token_usage"],
                v["payload"]["model"].as_str().unwrap_or("").to_string(),
                default_agent_id,
            )
        } else {
            continue;
        };
        if !usage_val.is_object() {
            continue;
        }
        let Some(ts) = parse_record_ts(&v) else {
            continue;
        };
        let usage = extract_kimi_usage_obj(usage_val);
        if usage_tokens(&usage) == 0 {
            continue;
        }
        let key = non_empty_str(&v["id"])
            .map(str::to_string)
            .or_else(|| Some(format!("kimi:{session_id}:{rec_agent}:{idx}")));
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

fn collect_wire_files_recursive(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if ft.is_dir() {
            collect_wire_files_recursive(&p, depth + 1, out);
        } else if ft.is_file() && p.file_name().and_then(|s| s.to_str()) == Some("wire.jsonl") {
            out.push(p);
        }
    }
}

/// Strictly infer `(session_id, agent_id, cwd)` from the fixed Kimi wire layout without walking
/// unboundedly up parent directories (which could escape into `~/.kimi-code/agents/`):
/// - v2: `<sid>/agents/<agent-id>/wire.jsonl`
/// - legacy: `<sid>/wire.jsonl`
fn infer_session_meta(wire_path: &Path) -> (String, String, String) {
    let parent = wire_path.parent();
    let grandparent = parent.and_then(Path::parent);
    let (sdir, agent_id) = if grandparent.and_then(Path::file_name).and_then(|s| s.to_str())
        == Some("agents")
    {
        let ag = parent
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .unwrap_or("main")
            .to_string();
        (grandparent.and_then(Path::parent), ag)
    } else {
        (parent, "main".to_string())
    };
    let sid = sdir
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let cwd = sdir
        .and_then(super::history::read_session_cwd)
        .unwrap_or_default();
    (sid, agent_id, cwd)
}

pub(crate) fn collect_usage(ctx: &LocalUsageContext<'_>) -> Option<LocalUsageBatch> {
    let mut files = Vec::new();
    for root in super::history::kimi_session_roots() {
        collect_wire_files_recursive(&root, 0, &mut files);
    }
    if files.is_empty() {
        return None;
    }
    let mut items = Vec::new();
    let mut saw_any_record = false;
    for path in files {
        let (inferred_sid, agent_id, inferred_cwd) = infer_session_meta(&path);
        let sid_tag = format!("{inferred_sid}\0{agent_id}");
        let parsed = cached_with_sid(&path, &sid_tag, parse_kimi_wire);
        if parsed.recs.is_empty() {
            continue;
        }
        saw_any_record = true;
        let raw_cwd = if parsed.cwd.is_empty() {
            inferred_cwd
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
    if !saw_any_record {
        // Do not suppress daemon SQLite `usage_log` fallback if local logs had no usable records.
        return None;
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
    fn parses_kimi_v2_time_ms_subagent_keys_and_legacy_status_usage() {
        let wire = [
            r#"{"type":"usage.record","time":1797422400000,"agentId":"sub-1","model":"kimi-k2.5","usage":{"input_other":1200,"output":350,"input_cache_read":600,"input_cache_creation":80}}"#,
            r#"{"timestamp":1797422500.0,"message":{"type":"StatusUpdate","payload":{"model":"kimi-k2","token_usage":{"input_other":400,"output":100,"input_cache_read":200,"input_cache_creation":0}}}}"#,
        ]
        .join("\n");
        let pf = parse_kimi_wire(&wire, "kimi-s1\0sub-1");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(pf.recs[0].ts, 1797422400000);
        assert_eq!(pf.recs[0].key.as_deref(), Some("kimi:kimi-s1:sub-1:0"));
        assert_eq!(pf.recs[0].usage.input_tokens, 1200);
        assert_eq!(pf.recs[1].usage.input_tokens, 400);
    }

    #[test]
    fn infer_session_meta_never_escapes_to_home_agents_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join(".kimi-code");
        std::fs::create_dir_all(home.join("agents")).unwrap();
        let legacy_wire = home.join("sessions/abc123/sid-42/wire.jsonl");
        std::fs::create_dir_all(legacy_wire.parent().unwrap()).unwrap();
        let (sid, ag, _) = infer_session_meta(&legacy_wire);
        assert_eq!(sid, "sid-42");
        assert_eq!(ag, "main");

        let v2_wire = home.join("sessions/abc123/sid-99/agents/worker-1/wire.jsonl");
        std::fs::create_dir_all(v2_wire.parent().unwrap()).unwrap();
        let (sid2, ag2, _) = infer_session_meta(&v2_wire);
        assert_eq!(sid2, "sid-99");
        assert_eq!(ag2, "worker-1");
    }
}
