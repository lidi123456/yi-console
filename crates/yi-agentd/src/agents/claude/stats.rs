//! Claude Code local JSONL usage parser.

use crate::stats::{push_deduped, u, ParsedFile, Rec};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use yi_proto::Usage;

pub(crate) fn parse_claude(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = vec![];
    let mut key_idx = HashMap::new();
    let mut cwd = String::new();
    let mut session_id = default_sid.to_string();
    let mut sid_from_log = false;
    for line in text.lines() {
        let want_usage = line.contains("\"usage\"") && line.contains("\"assistant\"");
        let want_meta = (cwd.is_empty() && line.contains("\"cwd\""))
            || (!sid_from_log && line.contains("\"sessionId\""));
        if !want_usage && !want_meta {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if cwd.is_empty() {
            if let Some(c) = v["cwd"].as_str().filter(|s| !s.is_empty()) {
                cwd = c.to_string();
            }
        }
        if !sid_from_log {
            if let Some(s) = v["sessionId"].as_str().filter(|s| !s.is_empty()) {
                session_id = s.to_string();
                sid_from_log = true;
            }
        }
        if !want_usage || v["type"] != "assistant" {
            continue;
        }
        let m = &v["message"];
        let us = &m["usage"];
        if !us.is_object() {
            continue;
        }
        let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) else {
            continue;
        };
        let model = m["model"].as_str().unwrap_or("").to_string();
        // Locally synthesized messages (error notices etc.) don't count.
        if model == "<synthetic>" {
            continue;
        }
        let key = match (m["id"].as_str(), v["requestId"].as_str()) {
            (Some(a), Some(b)) => Some(format!("{a}:{b}")),
            (Some(a), None) => Some(a.to_string()),
            _ => None,
        };
        push_deduped(
            &mut recs,
            &mut key_idx,
            Rec {
                ts,
                model,
                key,
                is_message: true,
                usage: Usage {
                    input_tokens: u(&us["input_tokens"]),
                    output_tokens: u(&us["output_tokens"]),
                    cache_read_tokens: u(&us["cache_read_input_tokens"]),
                    cache_write_tokens: u(&us["cache_creation_input_tokens"]),
                    cost_usd: 0.0,
                    credits: 0.0,
                },
            },
        );
    }
    ParsedFile {
        cwd,
        session_id,
        recs,
        child_conv_ids: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{collect_jsonl_roots, usage_from_batches, UsageQuery};
    use crate::store::Store;

    #[test]
    fn claude_dedupe_fields() {
        let line1 = r#"{"type":"assistant","cwd":"/repo/a","sessionId":"sess-1","timestamp":"2026-10-27T12:27:05.677Z","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":20,"output_tokens":3}}}"#;
        let line2 = r#"{"type":"assistant","cwd":"/repo/a","sessionId":"sess-1","timestamp":"2026-10-27T12:27:06.677Z","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":20,"output_tokens":30}}}"#;
        let text = format!("{line1}\n{line2}\n");
        let pf = parse_claude(&text, "file-stem");
        assert_eq!(pf.cwd, "/repo/a");
        assert_eq!(pf.session_id, "sess-1");
        assert_eq!(pf.recs.len(), 1);
        assert_eq!(pf.recs[0].key.as_deref(), Some("m1:r1"));
        assert_eq!(pf.recs[0].usage.cache_read_tokens, 20);
        assert_eq!(pf.recs[0].usage.output_tokens, 30);
        assert_eq!(pf.recs[0].model, "claude-opus-5-5");
        assert!(pf.recs[0].is_message);
    }

    #[test]
    fn claude_merges_streamed_blocks_keeping_final_output_and_cross_day() {
        let root = std::env::temp_dir().join(format!("yi-claude-stats-{}", uuid::Uuid::new_v4()));
        let acc_a = root.join("acc_a");
        let acc_b = root.join("acc_b");
        std::fs::create_dir_all(&acc_a).unwrap();
        std::fs::create_dir_all(&acc_b).unwrap();

        let b1 = r#"{"type":"assistant","cwd":"/repo/c","sessionId":"s-1","timestamp":"2026-11-10T23:59:59Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":100,"output_tokens":3}}}"#;
        let b2 = r#"{"type":"assistant","cwd":"/repo/c","sessionId":"s-1","timestamp":"2026-11-11T00:00:01Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":100,"output_tokens":850}}}"#;
        std::fs::write(acc_a.join("s-1.jsonl"), format!("{b1}\n{b2}\n")).unwrap();
        std::fs::write(acc_b.join("s-1.jsonl"), format!("{b1}\n{b2}\n")).unwrap();

        let store = Store::open_memory().unwrap();
        let q = UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-11".into()),
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let roots = vec![acc_a, acc_b];
        let v = usage_from_batches(&store, &q, now, |ctx| {
            collect_jsonl_roots(&roots, parse_claude, ctx)
                .map(|b| vec![("claude".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        assert_eq!(v["totals"]["claude"]["outputTokens"].as_u64(), Some(850));
        assert_eq!(v["totals"]["claude"]["inputTokens"].as_u64(), Some(10));
        assert_eq!(v["summary"]["messages"].as_u64(), Some(1));
        let daily = v["daily"].as_array().unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0]["day"].as_str(), Some("2026-11-11"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
