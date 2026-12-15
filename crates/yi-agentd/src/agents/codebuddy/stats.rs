//! CodeBuddy local JSONL usage parser (tokens and credits).

use crate::stats::{parsed_session_usage_map, push_deduped, u, ParsedFile, Rec};
use crate::util::parse_iso;
use serde_json::Value;
use std::collections::HashMap;
use yi_proto::Usage;

/// CodeBuddy session logs: `providerData.rawUsage` of assistant messages records both tokens and credits.
pub(crate) fn parse_codebuddy(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = vec![];
    let mut key_idx = HashMap::new();
    let mut cwd = String::new();
    let mut session_id = default_sid.to_string();
    let mut sid_from_log = false;
    for line in text.lines() {
        let has_pd = line.contains("\"providerData\"");
        let want_meta = (cwd.is_empty() && line.contains("\"cwd\""))
            || (!sid_from_log && line.contains("\"sessionId\""));
        if !has_pd && !want_meta {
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
        if !has_pd {
            continue;
        }
        let Some(ts) = v["timestamp"]
            .as_i64()
            .or_else(|| v["timestamp"].as_str().and_then(parse_iso))
        else {
            continue;
        };
        let pd = &v["providerData"];
        if !pd.is_object() {
            continue;
        }
        if v["type"] == "credit-usage" {
            let credits = pd["credit"].as_f64().unwrap_or(0.0).max(0.0);
            if credits <= 0.0 {
                continue;
            }
            let key = pd["stageId"]
                .as_str()
                .map(|s| format!("{}:{s}", pd["conversationRequestId"].as_str().unwrap_or("")))
                .or_else(|| v["id"].as_str().map(str::to_string));
            push_deduped(
                &mut recs,
                &mut key_idx,
                Rec {
                    ts,
                    model: String::new(),
                    key,
                    is_message: false,
                    usage: Usage {
                        credits,
                        ..Default::default()
                    },
                },
            );
            continue;
        }
        if v["type"] != "message" || v["role"] != "assistant" {
            continue;
        }
        let ru = if pd["rawUsage"].is_object() {
            &pd["rawUsage"]
        } else {
            &pd["usage"]
        };
        if !ru.is_object() {
            continue;
        }
        let key = pd["messageId"]
            .as_str()
            .or_else(|| v["id"].as_str())
            .map(str::to_string);
        let raw_in = u(&ru["prompt_tokens"])
            .max(u(&ru["input_tokens"]))
            .max(u(&ru["inputTokens"]));
        let output_tokens = u(&ru["completion_tokens"])
            .max(u(&ru["output_tokens"]))
            .max(u(&ru["outputTokens"]));
        let first_pos = |vals: &[&Value]| {
            vals.iter()
                .find_map(|x| x.as_u64().filter(|&n| n > 0))
                .unwrap_or(0)
        };
        let cache_read_tokens = first_pos(&[
            &ru["cache_read_input_tokens"],
            &ru["cacheReadInputTokens"],
            &ru["prompt_tokens_details"]["cached_tokens"],
            &ru["prompt_cache_hit_tokens"],
            &ru["inputTokensDetails"][0]["cached_tokens"],
            &ru["inputTokensDetails"][0]["cachedTokens"],
        ]);
        let cache_write_tokens = first_pos(&[
            &ru["cache_creation_input_tokens"],
            &ru["cacheCreationInputTokens"],
            &ru["prompt_cache_write_tokens"],
        ]);
        // prompt_tokens includes the cached part (OpenAI Chat format);
        // inputTokens with inputTokensDetails also includes cached tokens (OpenAI Responses format).
        let has_prompt = ru.get("prompt_tokens").is_some()
            || ru.get("prompt_tokens_details").is_some()
            || ru.get("prompt_cache_hit_tokens").is_some();
        let has_responses_cached = !has_prompt && ru["inputTokensDetails"].is_array();
        let input_tokens = if has_prompt {
            raw_in
                .saturating_sub(cache_read_tokens)
                .saturating_sub(cache_write_tokens)
        } else if has_responses_cached {
            raw_in.saturating_sub(cache_read_tokens)
        } else {
            raw_in
        };
        let credits = ru["credit"].as_f64().unwrap_or(0.0).max(0.0);
        if input_tokens == 0
            && output_tokens == 0
            && cache_read_tokens == 0
            && cache_write_tokens == 0
            && credits == 0.0
        {
            continue;
        }
        let model = pd["requestModelId"]
            .as_str()
            .or_else(|| pd["model"].as_str())
            .or_else(|| pd["requestModelName"].as_str())
            .unwrap_or("")
            .to_string();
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
    parsed_session_usage_map(parse_codebuddy(text, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codebuddy_tokens_and_credits() {
        let line = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-1","timestamp":1793350000000,"providerData":{"messageId":"msg-1","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":33154,"completion_tokens":109,"prompt_cache_hit_tokens":1408,"credit":5.2}}}"#;
        let credit_only = r#"{"type":"credit-usage","timestamp":1793350005000,"providerData":{"credit":1.5,"stageId":"st1","conversationRequestId":"cr1"}}"#;
        let pf = parse_codebuddy(&format!("{line}\n{credit_only}\n"), "fallback");
        assert_eq!(pf.cwd, "/repo/cb");
        assert_eq!(pf.session_id, "cb-1");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(pf.recs[0].model, "glm-5.3");
        assert_eq!(pf.recs[0].usage.input_tokens, 33154 - 1408);
        assert_eq!(pf.recs[0].usage.cache_read_tokens, 1408);
        assert_eq!(pf.recs[0].usage.output_tokens, 109);
        assert!((pf.recs[0].usage.credits - 5.2).abs() < 1e-6);
        assert!(pf.recs[0].is_message);
        assert!(!pf.recs[1].is_message);
    }

    #[test]
    fn codebuddy_includes_compact_and_handles_camel_case_cached_input() {
        let compact_line = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-1","timestamp":1793350000000,"providerData":{"agent":"compact","messageId":"msg-c","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":500,"completion_tokens":40,"prompt_cache_hit_tokens":100,"credit":0.5}}}"#;
        let responses_line = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-1","timestamp":1793350001000,"providerData":{"messageId":"msg-r","requestModelId":"gpt-5","rawUsage":{"inputTokens":1000,"outputTokens":50,"inputTokensDetails":[{"cached_tokens":400}],"credit":1.0}}}"#;
        let pf = parse_codebuddy(&format!("{compact_line}\n{responses_line}\n"), "fallback");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(pf.recs[0].usage.input_tokens, 400);
        assert_eq!(pf.recs[0].usage.output_tokens, 40);
        assert_eq!(pf.recs[1].usage.input_tokens, 600);
        assert_eq!(pf.recs[1].usage.cache_read_tokens, 400);
        assert_eq!(pf.recs[1].usage.output_tokens, 50);
    }
}
