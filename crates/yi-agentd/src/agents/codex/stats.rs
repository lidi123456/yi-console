//! Codex rollout JSONL usage parser.

use crate::stats::{cwd_key, u, ParsedFile, Rec};
use crate::util::parse_iso;
use serde_json::Value;
use yi_proto::Usage;

/// Codex `token_count` events carry cumulative totals; the difference between consecutive ones is this request's usage.
pub(crate) fn parse_codex(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = vec![];
    let mut model = String::new();
    let mut cwd = String::new();
    let mut session_id = default_sid.to_string();
    let mut prev: Option<(u64, u64, u64, u64)> = None;
    for line in text.lines() {
        let tc = line.contains("\"token_count\"");
        let turn_ctx = line.contains("\"turn_context\"");
        let sess_meta = line.contains("\"session_meta\"");
        if !tc && !turn_ctx && !sess_meta {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let p = &v["payload"];
        if v["type"] == "session_meta" {
            if let Some(parent_id) = p["source"]["subagent"]["thread_spawn"]["parent_thread_id"]
                .as_str()
                .or_else(|| p["source"]["subagent"]["parent_thread_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                session_id = parent_id.to_string();
            } else if session_id == default_sid {
                if let Some(id) = p["id"].as_str().filter(|s| !s.is_empty()) {
                    session_id = id.to_string();
                }
            }
            if cwd.is_empty() {
                if let Some(c) = p["cwd"].as_str().filter(|s| !s.is_empty()) {
                    cwd = c.to_string();
                }
            }
            continue;
        }
        if v["type"] == "turn_context" {
            if let Some(m) = p["model"].as_str() {
                model = m.to_string();
            }
            if cwd.is_empty() {
                if let Some(c) = p["cwd"].as_str().filter(|s| !s.is_empty()) {
                    cwd = c.to_string();
                }
            }
            continue;
        }
        if p["type"] != "token_count" {
            continue;
        }
        let t = &p["info"]["total_token_usage"];
        if !t.is_object() {
            continue;
        }
        let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) else {
            continue;
        };
        let cur = (
            u(&t["input_tokens"]),
            u(&t["cached_input_tokens"]),
            u(&t["output_tokens"]),
            u(&t["cache_write_input_tokens"]),
        );
        let last_obj = &p["info"]["last_token_usage"];
        let (input, cached, output, cache_write) = match prev {
            // A smaller total means a different thread (context compaction etc.), so start over.
            Some(b) if cur.0 >= b.0 && cur.2 >= b.2 => (
                cur.0 - b.0,
                cur.1.saturating_sub(b.1),
                cur.2 - b.2,
                cur.3.saturating_sub(b.3),
            ),
            _ => {
                let last = last_obj.is_object().then(|| {
                    (
                        u(&last_obj["input_tokens"]),
                        u(&last_obj["cached_input_tokens"]),
                        u(&last_obj["output_tokens"]),
                        u(&last_obj["cache_write_input_tokens"]),
                    )
                });
                match last {
                    Some(l) if (l.0 > 0 || l.2 > 0) && l.0 <= cur.0 && l.2 <= cur.2 => {
                        (l.0, l.1.min(l.0), l.2, l.3)
                    }
                    _ => cur,
                }
            }
        };
        prev = Some(cur);
        if input == 0 && output == 0 && cached == 0 && cache_write == 0 {
            continue;
        }
        let raw_ts = v["timestamp"].as_str().unwrap_or("");
        let key = Some(format!(
            "cx:{}:{}:{}:{}:{}:{}",
            cwd_key(&cwd),
            raw_ts,
            cur.0,
            cur.1,
            cur.2,
            cur.3
        ));
        recs.push(Rec {
            ts,
            model: model.clone(),
            key,
            is_message: true,
            usage: Usage {
                // OpenAI's input_tokens includes the cached part.
                input_tokens: input.saturating_sub(cached),
                output_tokens: output,
                cache_read_tokens: cached,
                cache_write_tokens: cache_write,
                cost_usd: 0.0,
                credits: 0.0,
            },
        });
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
    fn codex_deltas() {
        let tc = |i: u64, c: u64, o: u64| {
            format!(r#"{{"timestamp":"2026-10-28T04:13:33.094Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{i},"cached_input_tokens":{c},"output_tokens":{o}}}}}}}}}"#)
        };
        let text = [
            r#"{"timestamp":"2026-10-28T04:13:30.000Z","type":"session_meta","payload":{"id":"cx-1","cwd":"/repo/b"}}"#.to_string(),
            r#"{"timestamp":"2026-10-28T04:13:31.531Z","type":"turn_context","payload":{"model":"gpt-6.1-sol"}}"#.to_string(),
            tc(100, 80, 5),
            tc(100, 80, 5),
            tc(250, 200, 12),
        ]
        .join("\n");
        let pf = parse_codex(&text, "rollout-1");
        assert_eq!(pf.cwd, "/repo/b");
        assert_eq!(pf.session_id, "cx-1");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(
            (
                pf.recs[0].usage.input_tokens,
                pf.recs[0].usage.cache_read_tokens,
                pf.recs[0].usage.output_tokens
            ),
            (20, 80, 5)
        );
        assert_eq!(
            (
                pf.recs[1].usage.input_tokens,
                pf.recs[1].usage.cache_read_tokens,
                pf.recs[1].usage.output_tokens
            ),
            (30, 120, 7)
        );
        assert_eq!(pf.recs[1].model, "gpt-6.1-sol");
    }

    #[test]
    fn codex_dedupes_account_switch_and_fork_diffs_cache_write_and_merges_subagent_session() {
        let root = std::env::temp_dir().join(format!("yi-codex-stats-{}", uuid::Uuid::new_v4()));
        let acc_a = root.join("acc_a");
        let acc_b = root.join("acc_b");
        std::fs::create_dir_all(&acc_a).unwrap();
        std::fs::create_dir_all(&acc_b).unwrap();

        let meta_main = r#"{"timestamp":"2026-11-10T10:00:00Z","type":"session_meta","payload":{"id":"cx-main","cwd":"/repo/x"}}"#;
        let ctx = r#"{"timestamp":"2026-11-10T10:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4","cwd":"/repo/x"}}"#;
        let tc1 = r#"{"timestamp":"2026-11-10T10:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":60,"output_tokens":20,"cache_write_input_tokens":10},"last_token_usage":{"input_tokens":100,"cached_input_tokens":60,"output_tokens":20,"cache_write_input_tokens":10}}}}"#;
        let tc2 = r#"{"timestamp":"2026-11-10T10:01:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":260,"cached_input_tokens":180,"output_tokens":50,"cache_write_input_tokens":25},"last_token_usage":{"input_tokens":160,"cached_input_tokens":120,"output_tokens":30,"cache_write_input_tokens":15}}}}"#;
        let tc3 = r#"{"timestamp":"2026-11-10T10:02:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":360,"cached_input_tokens":240,"output_tokens":70,"cache_write_input_tokens":25},"last_token_usage":{"input_tokens":100,"cached_input_tokens":60,"output_tokens":20,"cache_write_input_tokens":0}}}}"#;

        std::fs::write(acc_a.join("rollout-main.jsonl"), format!("{meta_main}\n{ctx}\n{tc1}\n{tc2}\n")).unwrap();
        std::fs::write(acc_b.join("rollout-main.jsonl"), format!("{meta_main}\n{ctx}\n{tc1}\n{tc2}\n{tc3}\n")).unwrap();

        let meta_fork = r#"{"timestamp":"2026-11-10T10:05:00Z","type":"session_meta","payload":{"id":"cx-fork","cwd":"/repo/x"}}"#;
        let tc_fork = r#"{"timestamp":"2026-11-10T10:05:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":310,"cached_input_tokens":200,"output_tokens":60,"cache_write_input_tokens":25},"last_token_usage":{"input_tokens":50,"cached_input_tokens":20,"output_tokens":10,"cache_write_input_tokens":0}}}}"#;
        std::fs::write(acc_a.join("rollout-fork.jsonl"), format!("{meta_fork}\n{ctx}\n{tc_fork}\n")).unwrap();

        let meta_sub = r#"{"timestamp":"2026-11-10T10:06:00Z","type":"session_meta","payload":{"id":"cx-sub","cwd":"/repo/x","source":{"subagent":{"thread_spawn":{"parent_thread_id":"cx-main","depth":1}}}}}"#;
        let tc_sub = r#"{"timestamp":"2026-11-10T10:06:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":40,"cached_input_tokens":10,"output_tokens":5},"last_token_usage":{"input_tokens":40,"cached_input_tokens":10,"output_tokens":5}}}}"#;
        std::fs::write(acc_a.join("rollout-sub.jsonl"), format!("{meta_sub}\n{ctx}\n{tc_sub}\n")).unwrap();

        let store = Store::open_memory().unwrap();
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let roots = vec![acc_a, acc_b];
        let v = usage_from_batches(&store, &q, now, |ctx| {
            collect_jsonl_roots(&roots, parse_codex, ctx)
                .map(|b| vec![("codex".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        let tot = &v["totals"]["codex"];
        assert_eq!(tot["inputTokens"].as_u64(), Some(180));
        assert_eq!(tot["cacheReadTokens"].as_u64(), Some(270));
        assert_eq!(tot["outputTokens"].as_u64(), Some(85));
        assert_eq!(tot["cacheWriteTokens"].as_u64(), Some(25));
        assert_eq!(v["summary"]["sessions"].as_u64(), Some(2));

        let _ = std::fs::remove_dir_all(&root);
    }
}
