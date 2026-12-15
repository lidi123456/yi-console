//! Pi JSONL session usage parser (`~/.pi/agent/sessions/--<cwd>--/*.jsonl`).

use crate::stats::{normalize_cwd, ParsedFile, Rec};
use crate::util::parse_iso;
use serde_json::Value;

pub(crate) fn parse_pi(text: &str, default_sid: &str) -> ParsedFile {
    let mut cwd = String::new();
    let mut session_id = default_sid.to_string();
    let mut recs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let etype = v["type"].as_str().unwrap_or("");
        match etype {
            "session" => {
                if let Some(c) = v["cwd"].as_str().filter(|s| !s.is_empty()) {
                    cwd = normalize_cwd(c);
                }
                if let Some(id) = v["id"].as_str().filter(|s| !s.is_empty()) {
                    session_id = id.to_string();
                }
            }
            "message" => {
                let msg = &v["message"];
                if msg["role"].as_str() != Some("assistant") {
                    continue;
                }
                let Some(usage) = crate::adapters::pi::parse_usage(&msg["usage"]) else {
                    continue;
                };
                let ts = msg["timestamp"]
                    .as_i64()
                    .or_else(|| v["timestamp"].as_str().and_then(parse_iso))
                    .unwrap_or(0);
                if ts <= 0 {
                    continue;
                }
                let model = crate::adapters::pi::format_model_id(
                    msg["provider"].as_str(),
                    msg["model"].as_str(),
                )
                .unwrap_or_default();
                let key = v["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|id| format!("pi:{ts}:{id}"));
                recs.push(Rec {
                    ts,
                    model,
                    usage,
                    key,
                    is_message: true,
                });
            }
            "usage" | "compaction" | "branch_summary" => {
                let Some(usage) = crate::adapters::pi::parse_usage(&v["usage"]) else {
                    continue;
                };
                let ts = v["timestamp"].as_str().and_then(parse_iso).unwrap_or(0);
                if ts <= 0 {
                    continue;
                }
                let model = crate::adapters::pi::format_model_id(
                    v["provider"].as_str(),
                    v["model"].as_str(),
                )
                .unwrap_or_default();
                let key = v["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|id| format!("pi:{ts}:{id}"));
                recs.push(Rec {
                    ts,
                    model,
                    usage,
                    key,
                    is_message: false,
                });
            }
            _ => {}
        }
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
    fn pi_jsonl_usage_parses_tokens_and_cost() {
        let text = concat!(
            r#"{"type":"session","version":3,"id":"pi-s1","timestamp":"2026-12-11T07:00:00.000Z","cwd":"/repo/pi"}"#, "\n",
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-11T07:00:02.000Z","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","usage":{"input":1000,"output":250,"cacheRead":400,"cacheWrite":50,"cost":{"total":0.015}},"timestamp":1796972402000}}"#, "\n",
            r#"{"type":"usage","id":"u1","parentId":"m1","timestamp":"2026-12-11T07:00:05.000Z","kind":"cache_warm","provider":"openai","model":"gpt-6.2-sol","usage":{"input":0,"output":0,"cacheRead":500,"cacheWrite":0,"cost":{"total":0.001}}}"#, "\n",
        );
        let pf = parse_pi(text, "fallback");
        assert_eq!(pf.cwd, "/repo/pi");
        assert_eq!(pf.session_id, "pi-s1");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(pf.recs[0].model, "openai/gpt-6.2-sol");
        assert_eq!(pf.recs[0].usage.input_tokens, 1000);
        assert_eq!(pf.recs[0].usage.output_tokens, 250);
        assert_eq!(pf.recs[0].usage.cache_read_tokens, 400);
        assert_eq!(pf.recs[0].usage.cache_write_tokens, 50);
        assert!((pf.recs[0].usage.cost_usd - 0.015).abs() < 1e-6);
        assert_eq!(pf.recs[0].key.as_deref(), Some("pi:1796972402000:m1"));
        assert_eq!(pf.recs[1].key.as_deref(), Some("pi:1796972405000:u1"));
        assert!(pf.recs[0].is_message);
        assert!(!pf.recs[1].is_message);
    }

    #[test]
    fn pi_jsonl_usage_avoids_cross_session_short_id_collision_while_deduping_forks() {
        let root = std::env::temp_dir().join(format!("yi-pi-stats-{}", uuid::Uuid::new_v4()));
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let f1 = sessions.join("s1.jsonl");
        let f2 = sessions.join("s2.jsonl");
        let f_fork = sessions.join("s1_fork.jsonl");
        let s1_line = r#"{"type":"message","id":"deadbeef","parentId":null,"timestamp":"2026-12-11T07:00:02.000Z","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","usage":{"input":100,"output":20,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"timestamp":1796972402000}}"#;
        let s2_line = r#"{"type":"message","id":"deadbeef","parentId":null,"timestamp":"2026-12-11T08:00:02.000Z","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","usage":{"input":200,"output":30,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.02}},"timestamp":1796976002000}}"#;
        std::fs::write(
            &f1,
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"pi-1\",\"cwd\":\"/repo/pi\"}}\n{s1_line}\n"),
        )
        .unwrap();
        std::fs::write(
            &f2,
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"pi-2\",\"cwd\":\"/repo/pi\"}}\n{s2_line}\n"),
        )
        .unwrap();
        std::fs::write(
            &f_fork,
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"pi-1-fork\",\"cwd\":\"/repo/pi\"}}\n{s1_line}\n"),
        )
        .unwrap();

        let store = Store::open(&root.join("yi.db")).unwrap();
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let roots = vec![sessions];
        let v = usage_from_batches(&store, &q, 1796980000000, |ctx| {
            collect_jsonl_roots(&roots, parse_pi, ctx)
                .map(|b| vec![("pi".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        assert_eq!(v["totals"]["pi"]["inputTokens"].as_u64(), Some(300));
        assert_eq!(v["totals"]["pi"]["outputTokens"].as_u64(), Some(50));
        assert!((v["totals"]["pi"]["costUsd"].as_f64().unwrap() - 0.03).abs() < 1e-6);
        assert_eq!(v["summary"]["messages"].as_u64(), Some(2));
        let _ = std::fs::remove_dir_all(&root);
    }
}
