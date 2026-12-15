//! Antigravity brain transcript usage collector (subagent linking + partial coverage).

use crate::stats::{
    cached_with_sid, push_deduped, resolve_project_cwd, resolve_root_conv, u, LocalUsageBatch,
    LocalUsageContext, ParsedFile, Rec,
};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use yi_proto::{agent_ids, Usage};

fn parse_antigravity(text: &str, conv_id: &str) -> ParsedFile {
    let mut recs = vec![];
    let mut key_idx = HashMap::new();
    let mut child_conv_ids = vec![];
    let mut last_ts: Option<i64> = None;
    for line in text.lines() {
        let want_tokens = line.contains("\"input_tokens\"")
            || line.contains("\"output_tokens\"")
            || line.contains("\"cache_read_tokens\"")
            || line.contains("\"cache_write_tokens\"");
        let want_sub = line.contains("Created the following subagent");
        let want_ts = line.contains("\"USER_INPUT\"") || line.contains("\"PLANNER_RESPONSE\"");
        if !want_tokens && !want_sub && !want_ts {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ts_opt = v["created_at"]
            .as_str()
            .and_then(parse_iso)
            .or_else(|| v["timestamp"].as_str().and_then(parse_iso));
        if let Some(t) = ts_opt {
            last_ts = Some(t);
        }
        if want_sub && v["type"].as_str() == Some("GENERIC") {
            if let Some(c) = v["content"].as_str() {
                for cid in crate::adapters::acp::extract_agy_subagent_ids(c) {
                    if !child_conv_ids.iter().any(|x| x == &cid) {
                        child_conv_ids.push(cid);
                    }
                }
            }
        }
        if !want_tokens || v["status"].as_str() != Some("DONE") {
            continue;
        }
        let input_tokens = u(&v["input_tokens"]);
        let output_tokens = u(&v["output_tokens"]);
        let cache_read_tokens = u(&v["cache_read_tokens"]);
        let cache_write_tokens = u(&v["cache_write_tokens"]);
        if input_tokens == 0
            && output_tokens == 0
            && cache_read_tokens == 0
            && cache_write_tokens == 0
        {
            continue;
        }
        let Some(ts) = ts_opt.or(last_ts) else {
            continue;
        };
        let model = v["model"].as_str().unwrap_or("").to_string();
        let key = v["step_index"]
            .as_u64()
            .map(|idx| format!("agy:{conv_id}:{idx}"));
        let is_message = v["type"].as_str() == Some("PLANNER_RESPONSE");
        push_deduped(
            &mut recs,
            &mut key_idx,
            Rec {
                ts,
                model,
                key,
                is_message,
                usage: Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cost_usd: 0.0,
                    credits: 0.0,
                },
            },
        );
    }
    ParsedFile {
        cwd: String::new(),
        session_id: conv_id.to_string(),
        recs,
        child_conv_ids,
    }
}

/// Collect Antigravity brain transcripts (subagent -> root conversation linking + partial coverage).
pub(crate) fn collect_usage(
    brain_root: &Path,
    ctx: &LocalUsageContext<'_>,
) -> Option<LocalUsageBatch> {
    if !brain_root.is_dir() {
        return None;
    }
    let files = crate::history::antigravity_transcript_files(brain_root, 0);
    let mut parsed_agy: Vec<(String, Arc<ParsedFile>)> = Vec::with_capacity(files.len());
    let mut child_to_parent: HashMap<String, String> = HashMap::new();
    for (conv_id, path) in files {
        let pf = cached_with_sid(&path, &conv_id, parse_antigravity);
        for child in &pf.child_conv_ids {
            child_to_parent
                .entry(child.clone())
                .or_insert_with(|| conv_id.clone());
        }
        parsed_agy.push((conv_id, pf));
    }
    let mut items = vec![];
    let mut partial_first_ts: HashMap<String, i64> = HashMap::new();
    let agy_cwds = ctx.store.tool_external_cwds(agent_ids::ANTIGRAVITY).unwrap_or_default();
    for (conv_id, pf) in parsed_agy {
        if pf.recs.is_empty() {
            continue;
        }
        let root_sid = resolve_root_conv(&conv_id, &child_to_parent);
        if let Some(min_ts) = pf.recs.iter().map(|r| r.ts).min() {
            partial_first_ts
                .entry(conv_id.clone())
                .and_modify(|t| *t = (*t).min(min_ts))
                .or_insert(min_ts);
            partial_first_ts
                .entry(root_sid.clone())
                .and_modify(|t| *t = (*t).min(min_ts))
                .or_insert(min_ts);
        }
        if !pf.recs.iter().any(|r| r.ts >= ctx.since_ms) {
            continue;
        }
        let raw_cwd = agy_cwds
            .get(&conv_id)
            .or_else(|| agy_cwds.get(&root_sid))
            .map(String::as_str)
            .unwrap_or("");
        let proj_cwd = resolve_project_cwd(raw_cwd, ctx.wt_map);
        for r in pf.recs.iter() {
            items.push((r.clone(), proj_cwd.clone(), root_sid.clone()));
        }
    }
    if partial_first_ts.is_empty() {
        return None;
    }
    Some(LocalUsageBatch {
        items,
        partial_first_ts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{test_session_info, usage_from_batches, UsageQuery};
    use crate::store::Store;
    use yi_proto::ToolKind;

    #[test]
    fn antigravity_transcripts_subagents_and_legacy_usage_log_fallback() {
        let root = std::env::temp_dir().join(format!("yi-agy-stats-{}", uuid::Uuid::new_v4()));
        let brain = root.join("brain");
        let p_logs = brain.join("conv-parent").join(".system_generated").join("logs");
        let s_logs = brain.join("conv-sub").join(".system_generated").join("logs");
        std::fs::create_dir_all(&p_logs).unwrap();
        std::fs::create_dir_all(&s_logs).unwrap();

        let parent_lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-11T10:00:00Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T10:00:05Z","model":"gemini-4","input_tokens":100,"cache_read_tokens":300,"output_tokens":40}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-11T10:00:06Z","content":"Created At: t1\nCompleted At: t2\nCreated the following subagent:\n{\"conversationId\":\"conv-sub\"}"}"#,
        ]
        .join("\n");
        std::fs::write(p_logs.join("transcript.jsonl"), format!("{parent_lines}\n")).unwrap();
        std::fs::write(p_logs.join("transcript_full.jsonl"), format!("{parent_lines}\n")).unwrap();

        let sub_lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-11T10:00:07Z","content":"subtask"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T10:00:10Z","model":"gemini-4-flash","input_tokens":50,"cache_read_tokens":150,"output_tokens":20}"#,
        ]
        .join("\n");
        std::fs::write(s_logs.join("transcript.jsonl"), format!("{sub_lines}\n")).unwrap();

        let store = Store::open_memory().unwrap();
        let mut s_new = test_session_info("yi-new", ToolKind::Antigravity, "/repo/alpha", Some("gemini-4"), None);
        s_new.external_id = Some("conv-parent".into());
        store.save_session(&s_new).unwrap();
        let ts = parse_iso("2026-11-11T10:00:05Z").unwrap();
        store
            .log_usage(
                "yi-new",
                "antigravity",
                ts,
                &Usage {
                    input_tokens: 100,
                    output_tokens: 40,
                    cache_read_tokens: 300,
                    ..Default::default()
                },
                "/repo/alpha",
                "gemini-4",
                "conv-parent",
            )
            .unwrap();

        let mut s_old = test_session_info("yi-old", ToolKind::Antigravity, "/repo/alpha", Some("gemini-3"), None);
        s_old.external_id = Some("conv-legacy".into());
        store.save_session(&s_old).unwrap();
        store
            .log_usage(
                "yi-old",
                "antigravity",
                ts,
                &Usage {
                    input_tokens: 20,
                    output_tokens: 10,
                    ..Default::default()
                },
                "/repo/alpha",
                "gemini-3",
                "conv-legacy",
            )
            .unwrap();

        let q = UsageQuery {
            cwd: Some("/repo/alpha".into()),
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_from_batches(&store, &q, now, |ctx| {
            collect_usage(&brain, ctx)
                .map(|b| vec![("antigravity".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        let tot = &v["totals"]["antigravity"];
        assert_eq!(tot["inputTokens"].as_u64(), Some(170));
        assert_eq!(tot["cacheReadTokens"].as_u64(), Some(450));
        assert_eq!(tot["outputTokens"].as_u64(), Some(70));
        assert_eq!(v["summary"]["sessions"].as_u64(), Some(2));
        assert_eq!(v["models"]["antigravity"]["gemini-4"].as_f64(), Some(440.0));
        assert_eq!(v["models"]["antigravity"]["gemini-4-flash"].as_f64(), Some(220.0));
        assert_eq!(v["models"]["antigravity"]["gemini-3"].as_f64(), Some(30.0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn antigravity_partial_transcript_retains_earlier_db_usage_and_cross_day_subagent_keeps_cwd() {
        let root = std::env::temp_dir().join(format!("yi-agy-partial-{}", uuid::Uuid::new_v4()));
        let brain = root.join("brain");

        let conv_split = brain.join("conv-split").join(".system_generated").join("logs");
        std::fs::create_dir_all(&conv_split).unwrap();
        let split_lines = r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T10:00:00Z","model":"gemini-4","input_tokens":80,"output_tokens":20,"cache_read_tokens":200}"#;
        std::fs::write(conv_split.join("transcript.jsonl"), format!("{split_lines}\n")).unwrap();

        let p_logs = brain.join("conv-old-parent").join(".system_generated").join("logs");
        let c_logs = brain.join("conv-day2-sub").join(".system_generated").join("logs");
        std::fs::create_dir_all(&p_logs).unwrap();
        std::fs::create_dir_all(&c_logs).unwrap();
        let p_file = p_logs.join("transcript.jsonl");
        let p_lines = [
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-10T09:00:00Z","model":"gemini-4","input_tokens":10,"output_tokens":5}"#,
            r#"{"step_index":1,"type":"GENERIC","status":"DONE","created_at":"2026-11-10T09:00:05Z","content":"Created the following subagent:\n{\"conversationId\":\"conv-day2-sub\"}"}"#,
        ]
        .join("\n");
        std::fs::write(&p_file, format!("{p_lines}\n")).unwrap();
        let old_mtime = std::time::UNIX_EPOCH
            + std::time::Duration::from_millis(parse_iso("2026-11-10T09:00:10Z").unwrap() as u64);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p_file)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();
        std::fs::write(
            c_logs.join("transcript.jsonl"),
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T12:00:00Z","model":"gemini-4","input_tokens":40,"output_tokens":10}"#,
        )
        .unwrap();

        let store = Store::open_memory().unwrap();
        let mut s_split = test_session_info("yi-split", ToolKind::Antigravity, "/repo/split", Some("gemini-4"), None);
        s_split.external_id = Some("conv-split".into());
        store.save_session(&s_split).unwrap();
        let day1_ts = parse_iso("2026-11-10T11:00:00Z").unwrap();
        let day2_db_ts = parse_iso("2026-11-11T10:00:05Z").unwrap();
        store
            .log_usage("yi-split", "antigravity", day1_ts, &Usage { input_tokens: 30, output_tokens: 15, ..Default::default() }, "/repo/split", "gemini-4", "conv-split")
            .unwrap();
        store
            .log_usage("yi-split", "antigravity", day2_db_ts, &Usage { input_tokens: 80, output_tokens: 20, cache_read_tokens: 200, ..Default::default() }, "/repo/split", "gemini-4", "conv-split")
            .unwrap();

        let mut s_old_p = test_session_info("yi-old-p", ToolKind::Antigravity, "/repo/alpha", Some("gemini-4"), None);
        s_old_p.external_id = Some("conv-old-parent".into());
        store.save_session(&s_old_p).unwrap();

        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let run = |q: &UsageQuery| {
            usage_from_batches(&store, q, now, |ctx| {
                collect_usage(&brain, ctx)
                    .map(|b| vec![("antigravity".to_string(), b)])
                    .unwrap_or_default()
            })
            .unwrap()
        };

        let v_day1 = run(&UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-10".into()),
            cwd: Some("/repo/split".into()),
            ..Default::default()
        });
        assert_eq!(v_day1["totals"]["antigravity"]["inputTokens"].as_u64(), Some(30));
        assert_eq!(v_day1["totals"]["antigravity"]["outputTokens"].as_u64(), Some(15));

        let v_split_all = run(&UsageQuery {
            cwd: Some("/repo/split".into()),
            all: true,
            ..Default::default()
        });
        assert_eq!(v_split_all["totals"]["antigravity"]["inputTokens"].as_u64(), Some(110));
        assert_eq!(v_split_all["totals"]["antigravity"]["outputTokens"].as_u64(), Some(35));
        assert_eq!(v_split_all["totals"]["antigravity"]["cacheReadTokens"].as_u64(), Some(200));
        assert_eq!(v_split_all["summary"]["sessions"].as_u64(), Some(1));

        let v_day2_alpha = run(&UsageQuery {
            from: Some("2026-11-11".into()),
            to: Some("2026-11-11".into()),
            cwd: Some("/repo/alpha".into()),
            ..Default::default()
        });
        assert_eq!(v_day2_alpha["totals"]["antigravity"]["inputTokens"].as_u64(), Some(40));
        assert_eq!(v_day2_alpha["totals"]["antigravity"]["outputTokens"].as_u64(), Some(10));
        assert_eq!(v_day2_alpha["summary"]["sessions"].as_u64(), Some(1));

        let _ = std::fs::remove_dir_all(&root);
    }
}
