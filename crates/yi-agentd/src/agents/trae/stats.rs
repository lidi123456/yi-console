//! TRAE rollout JSONL usage parser (`$TRAECLI_HOME/sessions/**/rollout-*.jsonl`, with legacy
//! `$TRAE_HOME/sessions/` fallback).

use crate::stats::{cwd_key, u, ParsedFile, Rec};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use yi_proto::Usage;

/// Parse a TRAE rollout JSONL file (`session_meta`, `turn_context`, `event_msg`/`token_count`).
///
/// Like upstream rollout logs, `token_count` events report cumulative `total_token_usage`; consecutive
/// records are differenced to produce per-request token deltas.
pub(crate) fn parse_trae(text: &str, default_sid: &str) -> ParsedFile {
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
            if let Some(m) = p["model"].as_str().filter(|s| !s.is_empty()) {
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
            "tr:{}:{}:{}:{}:{}:{}",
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

/// Build a deduplicated per-event usage map for live per-turn incremental sync in `TraeDialect`.
pub(crate) fn session_usage(text: &str) -> HashMap<String, Usage> {
    let parsed = parse_trae(text, "live");
    let mut out = HashMap::new();
    for (idx, rec) in parsed.recs.into_iter().enumerate() {
        let k = rec.key.unwrap_or_else(|| format!("tr:idx:{idx}"));
        out.insert(k, rec.usage);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trae_rollout_deltas_and_subagent_merge() {
        let text = [
            r#"{"timestamp":"2026-11-10T10:00:00Z","type":"session_meta","payload":{"id":"tr-1","cwd":"/repo/app"}}"#,
            r#"{"timestamp":"2026-11-10T10:00:01Z","type":"turn_context","payload":{"model":"doubao-seed-code"}}"#,
            r#"{"timestamp":"2026-11-10T10:00:05Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":120,"output_tokens":30,"cache_write_input_tokens":10}}}}"#,
            r#"{"timestamp":"2026-11-10T10:00:09Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":120,"output_tokens":30,"cache_write_input_tokens":10}}}}"#,
            r#"{"timestamp":"2026-11-10T10:00:15Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":450,"cached_input_tokens":300,"output_tokens":80,"cache_write_input_tokens":25}}}}"#,
        ]
        .join("\n");

        let pf = parse_trae(&text, "rollout-1");
        assert_eq!(pf.cwd, "/repo/app");
        assert_eq!(pf.session_id, "tr-1");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(pf.recs[0].model, "doubao-seed-code");
        assert_eq!(
            (
                pf.recs[0].usage.input_tokens,
                pf.recs[0].usage.cache_read_tokens,
                pf.recs[0].usage.output_tokens,
                pf.recs[0].usage.cache_write_tokens
            ),
            (80, 120, 30, 10)
        );
        assert_eq!(
            (
                pf.recs[1].usage.input_tokens,
                pf.recs[1].usage.cache_read_tokens,
                pf.recs[1].usage.output_tokens,
                pf.recs[1].usage.cache_write_tokens
            ),
            (70, 180, 50, 15)
        );

        let live = session_usage(&text);
        assert_eq!(live.len(), 2);
    }
}
