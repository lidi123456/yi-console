//! Qoder local JSONL usage parser (credits and BYOK tokens).

use crate::stats::{parsed_session_usage_map, push_deduped, u, ParsedFile, Rec};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use yi_proto::Usage;

fn qoder_model_name(m: &str) -> &str {
    match m {
        "auto" => "Auto",
        "ultimate" => "Ultimate",
        "fast" => "Fast",
        "efficient" => "Efficient",
        "smodel" => "Sonus",
        "cmodel" => "Cantus",
        "qmodel_38max" => "Qwen3.8-Max",
        "qfmodel" => "Qwen3.8-Flash",
        "qmodel_latest" => "Qwen3.7-Max",
        "qmodel" => "Qwen3.7-Plus",
        "q35model" => "Qwen3.5-Plus",
        "kmodel_latest" => "Kimi-K3.1-Pro",
        "kmodel" => "Kimi-K2.8-Preview",
        "gmodel" => "GLM-5.3",
        "gfmodel" => "GLM-5.3-Flash",
        "gm51model" => "GLM-5.2",
        "dmodel" => "DeepSeek-V4-Pro",
        "dfmodel" => "DeepSeek-Flash",
        "mmodel" => "MiniMax-M3.1-Flash",
        _ => m,
    }
}

/// Qoder session logs share Claude's format, but token fields are all 0 for built-in models; usage is recorded in credits.
pub(crate) fn parse_qoder(text: &str, default_sid: &str) -> ParsedFile {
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
        let raw_model = m["model"].as_str().unwrap_or("");
        if raw_model == "<synthetic>" {
            continue;
        }
        let model = qoder_model_name(raw_model).to_string();
        let key = us["request_id"]
            .as_str()
            .or_else(|| v["requestTokenAnchor"]["requestId"].as_str())
            .map(str::to_string)
            .or_else(|| match (m["id"].as_str(), v["requestId"].as_str()) {
                (Some(a), Some(b)) => Some(format!("{a}:{b}")),
                (Some(a), None) => Some(a.to_string()),
                _ => None,
            });
        let credits = if us["billable"].as_bool() == Some(false) {
            0.0
        } else {
            us["credits"].as_f64().unwrap_or(0.0).max(0.0)
        };
        let input_tokens = u(&us["input_tokens"]);
        let output_tokens = u(&us["output_tokens"]);
        let cache_read_tokens = u(&us["cache_read_input_tokens"]);
        let cache_write_tokens = u(&us["cache_creation_input_tokens"]);
        if input_tokens == 0
            && output_tokens == 0
            && cache_read_tokens == 0
            && cache_write_tokens == 0
            && credits == 0.0
        {
            continue;
        }
        push_deduped(
            &mut recs,
            &mut key_idx,
            Rec {
                ts,
                model,
                key,
                is_message: true,
                usage: Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cost_usd: 0.0,
                    credits,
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

pub(crate) fn session_usage(text: &str) -> HashMap<String, Usage> {
    parsed_session_usage_map(parse_qoder(text, ""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{collect_jsonl_roots, usage_from_batches, UsageQuery};
    use crate::store::Store;

    #[test]
    fn qoder_credits() {
        let line = r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-10-30T08:46:43.852Z","message":{"id":"m1","model":"smodel","usage":{"input_tokens":0,"output_tokens":0,"credits":0.35,"billable":true,"request_id":"req-1"}}}"#;
        let pf = parse_qoder(line, "q-1");
        assert_eq!(pf.cwd, "/repo/q");
        assert_eq!(pf.session_id, "q-1");
        assert_eq!(pf.recs.len(), 1);
        assert_eq!(pf.recs[0].model, "Sonus");
        assert_eq!(pf.recs[0].key.as_deref(), Some("req-1"));
        assert!((pf.recs[0].usage.credits - 0.35).abs() < 1e-6);
    }

    #[test]
    fn mixed_model_units_separated() {
        let root = std::env::temp_dir().join(format!("yi-qoder-stats-{}", uuid::Uuid::new_v4()));
        let qoder_dir = root.join("qoder");
        std::fs::create_dir_all(&qoder_dir).unwrap();
        std::fs::write(
            qoder_dir.join("q1.jsonl"),
            [
                r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:00:00Z","message":{"id":"m1","model":"smodel","usage":{"input_tokens":0,"output_tokens":0,"credits":0.45,"billable":true,"request_id":"req-1"}}}"#,
                r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:05:00Z","message":{"id":"m2","model":"custom-byok","usage":{"input_tokens":300,"output_tokens":100,"credits":0.0,"request_id":"req-2"}}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        let store = Store::open_memory().unwrap();
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let roots = vec![qoder_dir];
        let v = usage_from_batches(&store, &q, now, |ctx| {
            collect_jsonl_roots(&roots, parse_qoder, ctx)
                .map(|b| vec![("qoder".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        assert_eq!(v["modelUnits"]["qoder"]["Sonus"].as_str(), Some("credits"));
        assert_eq!(v["modelUnits"]["qoder"]["custom-byok"].as_str(), Some("tokens"));
        assert!((v["models"]["qoder"]["Sonus"].as_f64().unwrap() - 0.45).abs() < 1e-6);
        assert_eq!(v["models"]["qoder"]["custom-byok"].as_f64(), Some(400.0));

        let _ = std::fs::remove_dir_all(&root);
    }
}
