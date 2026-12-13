//! Usage statistics: aggregated by day, by tool, and optionally by date range and project.
//!
//! Claude Code, Codex, Antigravity, Qoder, and CodeBuddy log the tokens/credits of every request locally
//! (`~/.claude/projects`, `~/.codex/sessions`, `~/.gemini/antigravity-cli/brain`, `~/.qoder/projects`,
//! `~/.codebuddy/projects`), including direct terminal use, so for these tools the logs are authoritative
//! (Antigravity falls back to `usage_log` for sessions without local transcript tokens). Sessions run
//! through Yi Console write those logs too and aren't counted twice. Kiro / Cursor keep no local records
//! we scan, so Yi Console's own `usage_log` (joined with `sessions`) is used.
//! Only Claude Code reports cost in Yi Console sessions, taken from `usage_log`.

use crate::store::Store;
use crate::util::{day_of, day_start_ms, now_ms, parse_iso};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use yi_proto::Usage;

#[derive(Default, Clone, Debug)]
pub struct UsageQuery {
    pub days: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub all: bool,
    pub cwd: Option<String>,
    pub tz_offset_min: i64,
}

/// One request from the logs
#[derive(Clone)]
struct Rec {
    ts: i64,
    model: String,
    usage: Usage,
    /// Claude writes the same message as several lines, one per content block; dedupe by message.id + requestId
    key: Option<String>,
    /// True for assistant responses (false for standalone credit-usage side records)
    is_message: bool,
}

#[derive(Clone)]
struct ParsedFile {
    cwd: String,
    session_id: String,
    recs: Vec<Rec>,
    child_conv_ids: Vec<String>,
}

/// Parsed log files: (mtime, size, parsed); not reread if the file hasn't changed
type Cache = HashMap<PathBuf, (SystemTime, u64, Arc<ParsedFile>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn cached_with_sid(
    path: &Path,
    default_sid: &str,
    parse: fn(&str, &str) -> ParsedFile,
) -> Arc<ParsedFile> {
    let meta = std::fs::metadata(path).ok();
    let stamp = meta
        .as_ref()
        .map(|m| (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len()));
    if let Some((mt, len)) = stamp {
        if let Some((m2, l2, v)) = CACHE
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .get(path)
        {
            if *m2 == mt && *l2 == len {
                return v.clone();
            }
        }
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let parsed = Arc::new(parse(&text, default_sid));
    if let Some((mt, len)) = stamp {
        CACHE
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(path.to_path_buf(), (mt, len, parsed.clone()));
    }
    parsed
}

fn cached(path: &Path, parse: fn(&str, &str) -> ParsedFile) -> Arc<ParsedFile> {
    let default_sid = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    cached_with_sid(path, default_sid, parse)
}

fn u(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn usage_tokens(us: &Usage) -> u64 {
    us.input_tokens + us.output_tokens + us.cache_read_tokens + us.cache_write_tokens
}

fn merge_rec(dst: &mut Rec, src: Rec) {
    let src_tok = usage_tokens(&src.usage);
    let dst_tok = usage_tokens(&dst.usage);
    if (dst.model.is_empty() && !src.model.is_empty())
        || (!src.model.is_empty() && src_tok > dst_tok)
    {
        dst.model = src.model;
    }
    dst.ts = dst.ts.max(src.ts);
    dst.is_message |= src.is_message;
    dst.usage.input_tokens = dst.usage.input_tokens.max(src.usage.input_tokens);
    dst.usage.output_tokens = dst.usage.output_tokens.max(src.usage.output_tokens);
    dst.usage.cache_read_tokens = dst.usage.cache_read_tokens.max(src.usage.cache_read_tokens);
    dst.usage.cache_write_tokens = dst.usage.cache_write_tokens.max(src.usage.cache_write_tokens);
    dst.usage.cost_usd = dst.usage.cost_usd.max(src.usage.cost_usd);
    dst.usage.credits = dst.usage.credits.max(src.usage.credits);
}

fn push_deduped(recs: &mut Vec<Rec>, key_idx: &mut HashMap<String, usize>, r: Rec) {
    if let Some(k) = &r.key {
        if let Some(&idx) = key_idx.get(k) {
            merge_rec(&mut recs[idx], r);
            return;
        }
        key_idx.insert(k.clone(), recs.len());
    }
    recs.push(r);
}

fn parse_claude(text: &str, default_sid: &str) -> ParsedFile {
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
        // Locally synthesized messages (error notices etc.) don't count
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

/// Codex token_count events carry cumulative totals; the difference between consecutive ones is this request's usage
fn parse_codex(text: &str, default_sid: &str) -> ParsedFile {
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
            // A smaller total means a different thread (context compaction etc.), so start over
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
                // OpenAI's input_tokens includes the cached part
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

/// Qoder session logs share Claude's format, but token fields are all 0 for built-in models; usage is recorded in credits
fn parse_qoder(text: &str, default_sid: &str) -> ParsedFile {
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

/// CodeBuddy session logs: providerData.rawUsage of assistant messages records both tokens and credits
fn parse_codebuddy(text: &str, default_sid: &str) -> ParsedFile {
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

fn parsed_session_usage_map(pf: ParsedFile) -> HashMap<String, Usage> {
    let mut out = HashMap::new();
    for (i, r) in pf.recs.into_iter().enumerate() {
        let k = r.key.unwrap_or_else(|| format!("_idx:{i}"));
        out.entry(k)
            .and_modify(|u: &mut Usage| {
                u.input_tokens = u.input_tokens.max(r.usage.input_tokens);
                u.output_tokens = u.output_tokens.max(r.usage.output_tokens);
                u.cache_read_tokens = u.cache_read_tokens.max(r.usage.cache_read_tokens);
                u.cache_write_tokens = u.cache_write_tokens.max(r.usage.cache_write_tokens);
                u.cost_usd = u.cost_usd.max(r.usage.cost_usd);
                u.credits = u.credits.max(r.usage.credits);
            })
            .or_insert(r.usage);
    }
    out
}

pub(crate) fn qoder_session_usage(text: &str) -> HashMap<String, Usage> {
    parsed_session_usage_map(parse_qoder(text, ""))
}

pub(crate) fn codebuddy_session_usage(text: &str) -> HashMap<String, Usage> {
    parsed_session_usage_map(parse_codebuddy(text, ""))
}

/// Files modified before since can't contain records from that period
fn recent_files(root: &Path, since: i64) -> Vec<PathBuf> {
    let mut v = vec![];
    crate::history::walk_jsonl(root, &mut v, 0);
    if since <= 0 {
        return v;
    }
    v.retain(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64 >= since)
            .unwrap_or(true)
    });
    v
}

fn normalize_cwd(p: &str) -> String {
    let mut s = p.trim();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{}", rest.trim_end_matches(['/', '\\']));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest;
    }
    let trimmed = s.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        if s.starts_with('/') {
            "/".to_string()
        } else {
            String::new()
        }
    } else if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    }
}

fn is_win_path(p: &str) -> bool {
    let b = p.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || p.starts_with(r"\\")
}

fn cwd_key(p: &str) -> String {
    let n = normalize_cwd(p);
    if cfg!(windows) || is_win_path(&n) {
        n.replace('\\', "/").to_lowercase()
    } else {
        n
    }
}

fn resolve_project_cwd(raw_cwd: &str, wt_map: &HashMap<String, String>) -> String {
    let n = normalize_cwd(raw_cwd);
    if n.is_empty() {
        return String::new();
    }
    if let Some(root) = wt_map.get(&cwd_key(&n)) {
        if !root.is_empty() {
            return root.clone();
        }
    }
    n
}

fn resolve_range(q: &UsageQuery, now: i64) -> (i64, Option<i64>, Value) {
    if q.all {
        return (0, None, json!({ "from": null, "to": null, "all": true }));
    }
    let from_opt = q
        .from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| day_start_ms(s, q.tz_offset_min).map(|ms| (s.to_string(), ms)));
    let to_opt = q
        .to
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| day_start_ms(s, q.tz_offset_min).map(|ms| (s.to_string(), ms)));

    match (from_opt, to_opt) {
        (Some((fs, fms)), Some((ts, tms))) => {
            let (fs, fms, ts, tms) = if fms > tms {
                (ts, tms, fs, fms)
            } else {
                (fs, fms, ts, tms)
            };
            return (
                fms,
                Some(tms + 86_400_000),
                json!({ "from": fs, "to": ts, "all": false }),
            );
        }
        (Some((fs, fms)), None) => {
            return (fms, None, json!({ "from": fs, "to": null, "all": false }));
        }
        (None, Some((ts, tms))) => {
            let fms = tms - 29 * 86_400_000;
            let fs = day_of(fms, q.tz_offset_min);
            return (
                fms,
                Some(tms + 86_400_000),
                json!({ "from": fs, "to": ts, "all": false }),
            );
        }
        (None, None) => {}
    }

    let days = q.days.unwrap_or(30).max(1);
    let today_str = day_of(now, q.tz_offset_min);
    let today_start = day_start_ms(&today_str, q.tz_offset_min).unwrap_or(now - 86_400_000);
    let since_ms = today_start - (days - 1) * 86_400_000;
    let from_str = day_of(since_ms, q.tz_offset_min);
    (
        since_ms,
        None,
        json!({ "from": from_str, "to": today_str, "all": false }),
    )
}

#[derive(Default)]
struct Agg {
    by_day: BTreeMap<(String, String), Usage>,
    totals: BTreeMap<String, Usage>,
    model_tokens: BTreeMap<String, BTreeMap<String, u64>>,
    model_credits: BTreeMap<String, BTreeMap<String, f64>>,
}

impl Agg {
    fn add(&mut self, tool: &str, day: String, model: &str, us: &Usage) {
        self.by_day.entry((day, tool.to_string())).or_default().add(us);
        self.totals.entry(tool.to_string()).or_default().add(us);
        if !model.is_empty() {
            let tokens = usage_tokens(us);
            if tokens > 0 {
                *self
                    .model_tokens
                    .entry(tool.to_string())
                    .or_default()
                    .entry(model.to_string())
                    .or_default() += tokens;
            }
            if us.credits > 0.0 {
                *self
                    .model_credits
                    .entry(tool.to_string())
                    .or_default()
                    .entry(model.to_string())
                    .or_default() += us.credits;
            }
        }
    }
}

fn add_project_weight(
    project_weights: &mut HashMap<String, (String, f64)>,
    proj_cwd: &str,
    us: &Usage,
) {
    if proj_cwd.is_empty() {
        return;
    }
    let tokens = usage_tokens(us);
    let w = if tokens > 0 {
        tokens as f64
    } else if us.credits > 0.0 {
        us.credits
    } else {
        us.cost_usd
    };
    if w <= 0.0 {
        return;
    }
    let key = cwd_key(proj_cwd);
    let entry = project_weights
        .entry(key)
        .or_insert_with(|| (proj_cwd.to_string(), 0.0));
    entry.1 += w;
}

/// Parse Pi JSONL session files (`~/.pi/agent/sessions/--<cwd>--/*.jsonl`).
fn parse_pi(text: &str, default_sid: &str) -> ParsedFile {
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

/// Read OpenCode assistant request usage directly from its local SQLite database (`opencode.db`),
/// supporting both v2 (`session_v2`/`session_message`) and v1 (`session`/`message`) schemas.
fn read_opencode_db_usage(
    db_path: &Path,
    since_ms: i64,
    until_ms: Option<i64>,
    wt_map: &HashMap<String, String>,
) -> Option<Vec<(Rec, String, String)>> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = rusqlite::Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(std::time::Duration::from_millis(500));

    let has_table = |name: &str| {
        con.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
            [name],
            |_| Ok(true),
        )
        .unwrap_or(false)
    };

    let until = until_ms.unwrap_or(i64::MAX);
    let mut items = Vec::new();

    if has_table("session_v2") && has_table("session_message") {
        let mut stmt = con
            .prepare(
                "SELECT m.id, m.session_id, m.time_created, m.data, s.directory \
                 FROM session_message m \
                 JOIN session_v2 s ON s.id = m.session_id \
                 WHERE m.type = 'assistant' AND m.time_created >= ?1 AND m.time_created < ?2",
            )
            .ok()?;
        let rows = stmt
            .query_map([since_ms, until], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .ok()?;
        for (mid, sid, ts, raw, dir) in rows.flatten() {
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let tok = &data["tokens"];
            let usage = Usage {
                input_tokens: u(&tok["input"]),
                output_tokens: u(&tok["output"]) + u(&tok["reasoning"]),
                cache_read_tokens: u(&tok["cache"]["read"]),
                cache_write_tokens: u(&tok["cache"]["write"]),
                cost_usd: data["cost"].as_f64().unwrap_or(0.0),
                credits: 0.0,
            };
            if usage_tokens(&usage) == 0 && usage.cost_usd == 0.0 {
                continue;
            }
            let model = match (
                data["model"]["providerID"].as_str().filter(|s| !s.is_empty()),
                data["model"]["id"].as_str().filter(|s| !s.is_empty()),
            ) {
                (Some(p), Some(m)) => format!("{p}/{m}"),
                (None, Some(m)) => m.to_string(),
                _ => String::new(),
            };
            let proj_cwd = resolve_project_cwd(&normalize_cwd(&dir), wt_map);
            items.push((
                Rec {
                    ts,
                    model,
                    usage,
                    key: Some(mid),
                    is_message: true,
                },
                proj_cwd,
                sid,
            ));
        }
        return Some(items);
    }

    if has_table("session") && has_table("message") {
        let mut stmt = con
            .prepare(
                "SELECT m.id, m.session_id, m.time_created, m.data, s.directory \
                 FROM message m \
                 JOIN session s ON s.id = m.session_id \
                 WHERE m.time_created >= ?1 AND m.time_created < ?2",
            )
            .ok()?;
        let rows = stmt
            .query_map([since_ms, until], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .ok()?;
        for (mid, sid, ts, raw, dir) in rows.flatten() {
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if data["role"].as_str() != Some("assistant") {
                continue;
            }
            let tok = &data["tokens"];
            let usage = Usage {
                input_tokens: u(&tok["input"]),
                output_tokens: u(&tok["output"]) + u(&tok["reasoning"]),
                cache_read_tokens: u(&tok["cache"]["read"]),
                cache_write_tokens: u(&tok["cache"]["write"]),
                cost_usd: data["cost"].as_f64().unwrap_or(0.0),
                credits: 0.0,
            };
            if usage_tokens(&usage) == 0 && usage.cost_usd == 0.0 {
                continue;
            }
            let model = match (
                data["providerID"].as_str().filter(|s| !s.is_empty()),
                data["modelID"].as_str().filter(|s| !s.is_empty()),
            ) {
                (Some(p), Some(m)) => format!("{p}/{m}"),
                (None, Some(m)) => m.to_string(),
                _ => String::new(),
            };
            let proj_cwd = resolve_project_cwd(&normalize_cwd(&dir), wt_map);
            items.push((
                Rec {
                    ts,
                    model,
                    usage,
                    key: Some(mid),
                    is_message: true,
                },
                proj_cwd,
                sid,
            ));
        }
        return Some(items);
    }

    None
}

pub fn usage(store: &Store, q: &UsageQuery) -> anyhow::Result<Value> {
    let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 5] = [
        ("claude", crate::history::claude_roots(), parse_claude),
        ("codex", crate::history::codex_roots(), parse_codex),
        ("qoder", crate::history::qoder_roots(), parse_qoder),
        ("codebuddy", vec![crate::history::codebuddy_root()], parse_codebuddy),
        ("pi", vec![crate::history::pi_sessions_root()], parse_pi),
    ];
    let agy_root = crate::history::antigravity_brain_root();
    let opencode_db = crate::adapters::acp::opencode::opencode_db_path();
    usage_with_sources_and_extras(store, q, now_ms(), &sources, Some(&agy_root), opencode_db.as_deref())
}

#[cfg(test)]
fn usage_with_sources(
    store: &Store,
    q: &UsageQuery,
    now: i64,
    sources: &[(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile)],
) -> anyhow::Result<Value> {
    usage_with_sources_and_agy(store, q, now, sources, None)
}

fn resolve_root_conv(id: &str, child_to_parent: &HashMap<String, String>) -> String {
    let mut cur = id;
    let mut seen = HashSet::new();
    while let Some(parent) = child_to_parent.get(cur) {
        if !seen.insert(cur) || parent == cur || parent.is_empty() {
            break;
        }
        cur = parent.as_str();
    }
    cur.to_string()
}

fn collect_tool_records(
    tool: &str,
    items: Vec<(Rec, String, String)>,
    since_ms: i64,
    until_ms: Option<i64>,
    want_cwd: Option<&str>,
    tz_offset_min: i64,
    agg: &mut Agg,
    project_weights: &mut HashMap<String, (String, f64)>,
    active_sessions: &mut HashSet<(String, String)>,
    messages: &mut u64,
) {
    let mut merged_keyed: HashMap<String, (Rec, String, String)> = HashMap::new();
    let mut unkeyed: Vec<(Rec, String, String)> = vec![];
    for (rec, proj_cwd, session_id) in items {
        if let Some(k) = &rec.key {
            if let Some((dst_rec, dst_cwd, dst_sid)) = merged_keyed.get_mut(k) {
                merge_rec(dst_rec, rec);
                if dst_cwd.is_empty() && !proj_cwd.is_empty() {
                    *dst_cwd = proj_cwd;
                }
                if dst_sid.is_empty() && !session_id.is_empty() {
                    *dst_sid = session_id;
                }
            } else {
                merged_keyed.insert(k.clone(), (rec, proj_cwd, session_id));
            }
        } else {
            unkeyed.push((rec, proj_cwd, session_id));
        }
    }

    for (r, proj_cwd, session_id) in merged_keyed.into_values().chain(unkeyed.into_iter()) {
        if r.ts < since_ms || until_ms.map_or(false, |u| r.ts >= u) {
            continue;
        }
        add_project_weight(project_weights, &proj_cwd, &r.usage);
        let cwd_matches = want_cwd
            .map_or(true, |want| !proj_cwd.is_empty() && cwd_key(&proj_cwd) == want);
        if !cwd_matches {
            continue;
        }
        agg.add(tool, day_of(r.ts, tz_offset_min), &r.model, &r.usage);
        if !session_id.is_empty() {
            active_sessions.insert((tool.to_string(), session_id));
        }
        if r.is_message {
            *messages += 1;
        }
    }
}

#[cfg(test)]
fn usage_with_sources_and_agy(
    store: &Store,
    q: &UsageQuery,
    now: i64,
    sources: &[(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile)],
    agy_brain_root: Option<&Path>,
) -> anyhow::Result<Value> {
    usage_with_sources_and_extras(store, q, now, sources, agy_brain_root, None)
}

fn usage_with_sources_and_extras(
    store: &Store,
    q: &UsageQuery,
    now: i64,
    sources: &[(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile)],
    agy_brain_root: Option<&Path>,
    opencode_db: Option<&Path>,
) -> anyhow::Result<Value> {
    let (since_ms, until_ms, range_val) = resolve_range(q, now);
    let want_cwd = q
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(cwd_key);

    let wt_raw = store.worktree_roots().unwrap_or_default();
    let wt_map: HashMap<String, String> = wt_raw
        .into_iter()
        .filter_map(|(wt, root)| {
            let k = cwd_key(&wt);
            let r = normalize_cwd(&root);
            (!k.is_empty() && !r.is_empty()).then_some((k, r))
        })
        .collect();

    let mut agg = Agg::default();
    let mut from_logs: Vec<&str> = vec![];
    let mut project_weights: HashMap<String, (String, f64)> = HashMap::new();
    let mut active_sessions: HashSet<(String, String)> = HashSet::new();
    let mut messages: u64 = 0;

    for &(tool, ref roots, parse) in sources {
        let existing: Vec<PathBuf> = roots.iter().filter(|r| r.is_dir()).cloned().collect();
        if existing.is_empty() {
            continue;
        }
        from_logs.push(tool);
        let mut items = vec![];
        for root in existing {
            for f in recent_files(&root, since_ms) {
                let pf = cached(&f, parse);
                let proj_cwd = resolve_project_cwd(&pf.cwd, &wt_map);
                for r in pf.recs.iter() {
                    items.push((r.clone(), proj_cwd.clone(), pf.session_id.clone()));
                }
            }
        }
        collect_tool_records(
            tool,
            items,
            since_ms,
            until_ms,
            want_cwd.as_deref(),
            q.tz_offset_min,
            &mut agg,
            &mut project_weights,
            &mut active_sessions,
            &mut messages,
        );
    }

    let mut agy_log_first_ts: HashMap<String, i64> = HashMap::new();
    if let Some(root) = agy_brain_root.filter(|r| r.is_dir()) {
        // Scan all Antigravity transcripts (relying on cached_with_sid's mtime/size cache) so subagents run
        // in the query window can still resolve older parent conversations and cwds across day boundaries.
        let files = crate::history::antigravity_transcript_files(root, 0);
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
        let agy_cwds = store.tool_external_cwds("antigravity").unwrap_or_default();
        for (conv_id, pf) in parsed_agy {
            if pf.recs.is_empty() {
                continue;
            }
            let root_sid = resolve_root_conv(&conv_id, &child_to_parent);
            if let Some(min_ts) = pf.recs.iter().map(|r| r.ts).min() {
                agy_log_first_ts
                    .entry(conv_id.clone())
                    .and_modify(|t| *t = (*t).min(min_ts))
                    .or_insert(min_ts);
                agy_log_first_ts
                    .entry(root_sid.clone())
                    .and_modify(|t| *t = (*t).min(min_ts))
                    .or_insert(min_ts);
            }
            if !pf.recs.iter().any(|r| r.ts >= since_ms) {
                continue;
            }
            let raw_cwd = agy_cwds
                .get(&conv_id)
                .or_else(|| agy_cwds.get(&root_sid))
                .map(String::as_str)
                .unwrap_or("");
            let proj_cwd = resolve_project_cwd(raw_cwd, &wt_map);
            for r in pf.recs.iter() {
                items.push((r.clone(), proj_cwd.clone(), root_sid.clone()));
            }
        }
        if !agy_log_first_ts.is_empty() {
            from_logs.push("antigravity");
            collect_tool_records(
                "antigravity",
                items,
                since_ms,
                until_ms,
                want_cwd.as_deref(),
                q.tz_offset_min,
                &mut agg,
                &mut project_weights,
                &mut active_sessions,
                &mut messages,
            );
        }
    }

    if let Some(db_path) = opencode_db.filter(|p| p.is_file()) {
        if let Some(items) = read_opencode_db_usage(db_path, since_ms, until_ms, &wt_map) {
            from_logs.push("opencode");
            collect_tool_records(
                "opencode",
                items,
                since_ms,
                until_ms,
                want_cwd.as_deref(),
                q.tz_offset_min,
                &mut agg,
                &mut project_weights,
                &mut active_sessions,
                &mut messages,
            );
        }
    }

    // Yi Console's own records: for tools whose logs already include tokens and credits, take only cost (Claude);
    // for Antigravity, skip rows starting within transcript log coverage and retain earlier rows without local
    // transcript tokens; take everything for Kiro / Cursor.
    const AGY_LOG_COVER_SKEW_MS: i64 = 60_000;
    let mut non_log_rows: HashMap<String, u64> = HashMap::new();
    for row in store.usage_rows_range(since_ms, until_ms)? {
        let proj_cwd = resolve_project_cwd(&row.cwd, &wt_map);
        let cwd_matches = want_cwd
            .as_ref()
            .map_or(true, |want| !proj_cwd.is_empty() && cwd_key(&proj_cwd) == *want);

        let covered_by_logs = if row.tool == "antigravity" {
            !row.external_id.is_empty()
                && agy_log_first_ts
                    .get(&row.external_id)
                    .is_some_and(|&first_ts| row.ts >= first_ts.saturating_sub(AGY_LOG_COVER_SKEW_MS))
        } else {
            from_logs.contains(&row.tool.as_str())
        };
        if covered_by_logs {
            // OpenCode and Pi logs already record USD cost directly; skip usage_log cost to avoid double counting.
            if matches!(row.tool.as_str(), "opencode" | "pi") || row.usage.cost_usd == 0.0 || !cwd_matches {
                continue;
            }
            let us = Usage {
                cost_usd: row.usage.cost_usd,
                ..Default::default()
            };
            agg.add(&row.tool, day_of(row.ts, q.tz_offset_min), "", &us);
            continue;
        }

        add_project_weight(&mut project_weights, &proj_cwd, &row.usage);
        if !cwd_matches {
            continue;
        }
        agg.add(
            &row.tool,
            day_of(row.ts, q.tz_offset_min),
            &row.model,
            &row.usage,
        );
        let active_sid = if row.tool == "antigravity" && !row.external_id.is_empty() {
            row.external_id.clone()
        } else {
            row.session_id.clone()
        };
        active_sessions.insert((row.tool.clone(), active_sid));
        *non_log_rows.entry(row.session_id).or_default() += 1;
    }

    if !non_log_rows.is_empty() {
        let sids: Vec<String> = non_log_rows.keys().cloned().collect();
        let ev_counts = store
            .message_counts_by_session(since_ms, until_ms, &sids)
            .unwrap_or_default();
        for (sid, row_cnt) in non_log_rows {
            messages += ev_counts
                .get(&sid)
                .copied()
                .filter(|&n| n > 0)
                .unwrap_or(row_cnt);
        }
    }

    let active_days_count = agg
        .by_day
        .iter()
        .filter(|(_, us)| usage_tokens(us) > 0 || us.credits > 0.0 || us.cost_usd > 0.0)
        .map(|((day, _), _)| day.as_str())
        .collect::<HashSet<&str>>()
        .len() as u64;

    let (total_in, total_cr, total_cw, has_any_tokens) = agg.totals.values().fold(
        (0u64, 0u64, 0u64, false),
        |(i, cr, cw, any_tok), us| {
            (
                i + us.input_tokens,
                cr + us.cache_read_tokens,
                cw + us.cache_write_tokens,
                any_tok || usage_tokens(us) > 0,
            )
        },
    );
    let cache_denom = total_in + total_cr + total_cw;
    let cache_hit_rate = (cache_denom > 0).then(|| total_cr as f64 / cache_denom as f64);

    let mut models_out: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    let mut model_units_out: BTreeMap<String, BTreeMap<String, &'static str>> = BTreeMap::new();
    for (tool, tok_map) in &agg.model_tokens {
        for (model, &toks) in tok_map {
            if toks > 0 {
                models_out
                    .entry(tool.clone())
                    .or_default()
                    .insert(model.clone(), toks as f64);
                model_units_out
                    .entry(tool.clone())
                    .or_default()
                    .insert(model.clone(), "tokens");
            }
        }
    }
    for (tool, cred_map) in &agg.model_credits {
        for (model, &creds) in cred_map {
            if creds <= 0.0 {
                continue;
            }
            let has_tok = agg
                .model_tokens
                .get(tool)
                .and_then(|m| m.get(model))
                .copied()
                .unwrap_or(0)
                > 0;
            if !has_tok {
                models_out
                    .entry(tool.clone())
                    .or_default()
                    .insert(model.clone(), creds);
                model_units_out
                    .entry(tool.clone())
                    .or_default()
                    .insert(model.clone(), "credits");
            }
        }
    }

    let mut top_model: Option<(String, String, f64)> = None;
    if has_any_tokens {
        for (tool, tok_map) in &agg.model_tokens {
            for (model, &toks) in tok_map {
                let val = toks as f64;
                if val > 0.0
                    && top_model
                        .as_ref()
                        .map_or(true, |(_, _, best)| val > *best)
                {
                    top_model = Some((tool.clone(), model.clone(), val));
                }
            }
        }
    } else {
        for (tool, cred_map) in &agg.model_credits {
            for (model, &creds) in cred_map {
                if creds > 0.0
                    && top_model
                        .as_ref()
                        .map_or(true, |(_, _, best)| creds > *best)
                {
                    top_model = Some((tool.clone(), model.clone(), creds));
                }
            }
        }
    }

    let mut projects: Vec<(String, f64)> = project_weights.into_values().collect();
    projects.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let projects_json: Vec<Value> = projects
        .into_iter()
        .take(100)
        .map(|(cwd, weight)| json!({ "cwd": cwd, "weight": weight }))
        .collect();

    let daily: Vec<Value> = agg
        .by_day
        .into_iter()
        .map(|((day, tool), usage)| json!({"day": day, "tool": tool, "usage": usage}))
        .collect();

    let summary = json!({
        "sessions": active_sessions.len() as u64,
        "messages": messages,
        "activeDays": active_days_count,
        "cacheHitRate": cache_hit_rate,
        "topModel": top_model.as_ref().map(|(_, m, _)| m.as_str()),
        "topModelTool": top_model.as_ref().map(|(t, _, _)| t.as_str()),
    });

    Ok(json!({
        "daily": daily,
        "totals": agg.totals,
        "models": models_out,
        "modelUnits": model_units_out,
        "fromLogs": from_logs,
        "summary": summary,
        "projects": projects_json,
        "range": range_val,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    use yi_proto::{Event, EventBody, SessionInfo, SessionMode, SessionStatus, SessionWorktree, ToolKind};

    fn test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("yi-stats-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn session_info(id: &str, tool: ToolKind, cwd: &str, model: Option<&str>, repo_root: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            tool,
            mode: SessionMode::Structured,
            cwd: cwd.into(),
            title: id.into(),
            title_auto: false,
            status: SessionStatus::Idle,
            external_id: None,
            created_at: 1,
            updated_at: 1,
            last_process_error_at: None,
            last_seq: 0,
            pending_permissions: 0,
            usage: Usage::default(),
            model: model.map(str::to_string),
            command: None,
            context_percent: None,
            model_config_options: vec![],
            model_config_pending: false,
            permission_mode: None,
            effort: None,
            pinned: false,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            parent_id: None,
            workspace_dir: None,
            side_chat: false,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
            browser_profile_id: None,
            pending: None,
            turn: None,
            bot: None,
            client_mcp: vec![],
            append_system_prompt: None,
            account_id: None,
            account_label: None,
            checkpoints: vec![],
            review: None,
            worktree: repo_root.map(|r| SessionWorktree {
                repo_root: r.into(),
                branch: "feat/x".into(),
                base_branch: Some("main".into()),
                base_commit: None,
                temporary_branch: false,
                attached: false,
            }),
            browser: None,
            acp_agent_id: None,
            acp_agent_name: None,
        }
    }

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
    fn custom_range_all_cwd_filter_and_summary() {
        let root = test_dir("range-cwd");
        let claude_dir = root.join("claude");
        std::fs::create_dir_all(&claude_dir).unwrap();

        // Session 1 in /repo/alpha on 2026-11-10 UTC and 2026-11-12 UTC
        let f1 = claude_dir.join("s-alpha.jsonl");
        let mut h1 = std::fs::File::create(&f1).unwrap();
        writeln!(
            h1,
            r#"{{"type":"assistant","cwd":"/repo/alpha/","sessionId":"s-alpha","timestamp":"2026-11-10T10:00:00Z","requestId":"r1","message":{{"id":"m1","model":"claude-opus-4-6","usage":{{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":400,"output_tokens":50}}}}}}"#
        ).unwrap();
        writeln!(
            h1,
            r#"{{"type":"assistant","cwd":"/repo/alpha","sessionId":"s-alpha","timestamp":"2026-11-12T10:00:00Z","requestId":"r2","message":{{"id":"m2","model":"claude-opus-4-6","usage":{{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":400,"output_tokens":50}}}}}}"#
        ).unwrap();

        // Session 2 in a managed worktree of /repo/alpha on 2026-11-11 UTC
        let f2 = claude_dir.join("s-wt.jsonl");
        let mut h2 = std::fs::File::create(&f2).unwrap();
        writeln!(
            h2,
            r#"{{"type":"assistant","cwd":"/repo/alpha-wt","sessionId":"s-wt","timestamp":"2026-11-11T10:00:00Z","requestId":"r3","message":{{"id":"m3","model":"claude-sonnet-4-6","usage":{{"input_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":150,"output_tokens":20}}}}}}"#
        ).unwrap();

        let store = Store::open_memory().unwrap();
        store
            .save_session(&session_info(
                "s-wt-yi",
                ToolKind::Claude,
                "/repo/alpha-wt",
                Some("claude-sonnet-4-6"),
                Some("/repo/alpha"),
            ))
            .unwrap();
        store
            .save_session(&session_info(
                "ag-1",
                ToolKind::Antigravity,
                "/repo/beta",
                Some("gemini-4"),
                None,
            ))
            .unwrap();
        let ag_ts = parse_iso("2026-11-11T15:00:00Z").unwrap();
        store
            .log_usage(
                "ag-1",
                "antigravity",
                ag_ts,
                &Usage {
                    input_tokens: 200,
                    output_tokens: 100,
                    cache_read_tokens: 800,
                    cache_write_tokens: 0,
                    cost_usd: 0.0,
                    credits: 0.0,
                },
                "/repo/beta",
                "gemini-4",
                "",
            )
            .unwrap();
        store
            .append_event(
                "ag-1",
                &Event {
                    seq: 1,
                    ts: ag_ts - 1000,
                    body: EventBody::UserMessage {
                        text: "hi".into(),
                        images: vec![],
                        origin: None,
                    },
                },
            )
            .unwrap();
        store
            .append_event(
                "ag-1",
                &Event {
                    seq: 2,
                    ts: ag_ts,
                    body: EventBody::AssistantText {
                        id: "a1".into(),
                        text: "ok".into(),
                    },
                },
            )
            .unwrap();

        let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 1] =
            [("claude", vec![claude_dir.clone()], parse_claude)];
        let now = parse_iso("2026-11-27T08:00:00Z").unwrap();

        // 1) Custom range 2026-11-10..=2026-11-11 excludes 2026-11-12
        let q1 = UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-11".into()),
            ..Default::default()
        };
        let v1 = usage_with_sources(&store, &q1, now, &sources).unwrap();
        assert_eq!(v1["daily"].as_array().unwrap().len(), 3); // claude 11-10, claude 11-11, antigravity 11-11
        assert_eq!(v1["summary"]["sessions"].as_u64(), Some(3)); // s-alpha, s-wt, ag-1
        assert_eq!(v1["summary"]["messages"].as_u64(), Some(4)); // 2 claude + 2 ag events
        assert_eq!(v1["summary"]["activeDays"].as_u64(), Some(2));
        assert_eq!(v1["summary"]["topModel"].as_str(), Some("gemini-4"));
        assert_eq!(v1["projects"].as_array().unwrap().len(), 2); // /repo/alpha (merged wt) and /repo/beta

        // 2) Filter by /repo/alpha keeps projects list intact (both alpha & beta) while filtering totals/summary
        let q2 = UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-12".into()),
            cwd: Some("/repo/alpha".into()),
            ..Default::default()
        };
        let v2 = usage_with_sources(&store, &q2, now, &sources).unwrap();
        assert_eq!(v2["projects"].as_array().unwrap().len(), 2);
        assert_eq!(v2["summary"]["sessions"].as_u64(), Some(2)); // s-alpha + s-wt
        assert_eq!(v2["summary"]["messages"].as_u64(), Some(3));
        assert_eq!(v2["summary"]["activeDays"].as_u64(), Some(3));
        assert_eq!(v2["totals"]["antigravity"], Value::Null);
        assert_eq!(v2["summary"]["topModel"].as_str(), Some("claude-opus-4-6"));
        let hit = v2["summary"]["cacheHitRate"].as_f64().unwrap();
        // (400 + 400 + 150) / (100 + 400 + 100 + 400 + 50 + 150) = 950 / 1200
        assert!((hit - 950.0 / 1200.0).abs() < 1e-6);

        // 3) all: true includes everything regardless of age
        let q3 = UsageQuery {
            all: true,
            ..Default::default()
        };
        let v3 = usage_with_sources(&store, &q3, now, &sources).unwrap();
        assert_eq!(v3["range"]["all"].as_bool(), Some(true));
        assert_eq!(v3["summary"]["sessions"].as_u64(), Some(3));
        assert_eq!(v3["summary"]["activeDays"].as_u64(), Some(3));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_merges_streamed_blocks_keeping_final_output_and_cross_day() {
        let root = test_dir("claude-merge");
        let acc_a = root.join("acc_a");
        let acc_b = root.join("acc_b");
        std::fs::create_dir_all(&acc_a).unwrap();
        std::fs::create_dir_all(&acc_b).unwrap();

        let b1 = r#"{"type":"assistant","cwd":"/repo/c","sessionId":"s-1","timestamp":"2026-11-10T23:59:59Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":100,"output_tokens":3}}}"#;
        let b2 = r#"{"type":"assistant","cwd":"/repo/c","sessionId":"s-1","timestamp":"2026-11-11T00:00:01Z","requestId":"req-1","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":100,"output_tokens":850}}}"#;
        std::fs::write(acc_a.join("s-1.jsonl"), format!("{b1}\n{b2}\n")).unwrap();
        // Account switch copy in second root with identical first block and final block
        std::fs::write(acc_b.join("s-1.jsonl"), format!("{b1}\n{b2}\n")).unwrap();

        let store = Store::open_memory().unwrap();
        let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 1] =
            [("claude", vec![acc_a, acc_b], parse_claude)];
        let q = UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-11".into()),
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_with_sources(&store, &q, now, &sources).unwrap();
        assert_eq!(v["totals"]["claude"]["outputTokens"].as_u64(), Some(850));
        assert_eq!(v["totals"]["claude"]["inputTokens"].as_u64(), Some(10));
        assert_eq!(v["summary"]["messages"].as_u64(), Some(1));
        let daily = v["daily"].as_array().unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0]["day"].as_str(), Some("2026-11-11"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_dedupes_account_switch_and_fork_diffs_cache_write_and_merges_subagent_session() {
        let root = test_dir("codex-dedupe");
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
        // Account B copied rollout (tc1, tc2) + one new turn (tc3)
        std::fs::write(acc_b.join("rollout-main.jsonl"), format!("{meta_main}\n{ctx}\n{tc1}\n{tc2}\n{tc3}\n")).unwrap();

        // Forked rollout starting with cumulative totals from parent plus its own first turn
        let meta_fork = r#"{"timestamp":"2026-11-10T10:05:00Z","type":"session_meta","payload":{"id":"cx-fork","cwd":"/repo/x"}}"#;
        let tc_fork = r#"{"timestamp":"2026-11-10T10:05:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":310,"cached_input_tokens":200,"output_tokens":60,"cache_write_input_tokens":25},"last_token_usage":{"input_tokens":50,"cached_input_tokens":20,"output_tokens":10,"cache_write_input_tokens":0}}}}"#;
        std::fs::write(acc_a.join("rollout-fork.jsonl"), format!("{meta_fork}\n{ctx}\n{tc_fork}\n")).unwrap();

        // Subagent rollout belonging to cx-main should merge into cx-main's session count
        let meta_sub = r#"{"timestamp":"2026-11-10T10:06:00Z","type":"session_meta","payload":{"id":"cx-sub","cwd":"/repo/x","source":{"subagent":{"thread_spawn":{"parent_thread_id":"cx-main","depth":1}}}}}"#;
        let tc_sub = r#"{"timestamp":"2026-11-10T10:06:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":40,"cached_input_tokens":10,"output_tokens":5},"last_token_usage":{"input_tokens":40,"cached_input_tokens":10,"output_tokens":5}}}}"#;
        std::fs::write(acc_a.join("rollout-sub.jsonl"), format!("{meta_sub}\n{ctx}\n{tc_sub}\n")).unwrap();

        let store = Store::open_memory().unwrap();
        let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 1] =
            [("codex", vec![acc_a, acc_b], parse_codex)];
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_with_sources(&store, &q, now, &sources).unwrap();
        let tot = &v["totals"]["codex"];
        // Non-cached input: (100-60) + (160-120) + (100-60) + (50-20) + (40-10) = 40 + 40 + 40 + 30 + 30 = 180
        assert_eq!(tot["inputTokens"].as_u64(), Some(180));
        // Cached read: 60 + 120 + 60 + 20 + 10 = 270
        assert_eq!(tot["cacheReadTokens"].as_u64(), Some(270));
        // Output: 20 + 30 + 20 + 10 + 5 = 85
        assert_eq!(tot["outputTokens"].as_u64(), Some(85));
        // Cache write (properly diffed): 10 + 15 + 0 + 0 + 0 = 25
        assert_eq!(tot["cacheWriteTokens"].as_u64(), Some(25));
        // Sessions: cx-main (including cx-sub) + cx-fork = 2
        assert_eq!(v["summary"]["sessions"].as_u64(), Some(2));

        let _ = std::fs::remove_dir_all(&root);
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

    #[test]
    fn antigravity_transcripts_subagents_and_legacy_usage_log_fallback() {
        let root = test_dir("agy-logs");
        let brain = root.join("brain");
        let p_logs = brain.join("conv-parent").join(".system_generated").join("logs");
        let s_logs = brain.join("conv-sub").join(".system_generated").join("logs");
        std::fs::create_dir_all(&p_logs).unwrap();
        std::fs::create_dir_all(&s_logs).unwrap();

        let parent_lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-11T10:00:00Z","content":"hi"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T10:00:05Z","model":"gemini-4","input_tokens":100,"cache_read_tokens":300,"output_tokens":40}"#,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-11T10:00:06Z","content":"Created At: t1\nCompleted At: t2\nCreated the following subagent:\n{\"conversationId\":\"conv-sub\"}"}"#,
        ].join("\n");
        std::fs::write(p_logs.join("transcript.jsonl"), format!("{parent_lines}\n")).unwrap();
        // Write transcript_full.jsonl too; must NOT be double counted
        std::fs::write(p_logs.join("transcript_full.jsonl"), format!("{parent_lines}\n")).unwrap();

        let sub_lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-11T10:00:07Z","content":"subtask"}"#,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T10:00:10Z","model":"gemini-4-flash","input_tokens":50,"cache_read_tokens":150,"output_tokens":20}"#,
        ].join("\n");
        std::fs::write(s_logs.join("transcript.jsonl"), format!("{sub_lines}\n")).unwrap();

        let store = Store::open_memory().unwrap();
        let mut s_new = session_info("yi-new", ToolKind::Antigravity, "/repo/alpha", Some("gemini-4"), None);
        s_new.external_id = Some("conv-parent".into());
        store.save_session(&s_new).unwrap();
        let ts = parse_iso("2026-11-11T10:00:05Z").unwrap();
        // Active session also wrote usage_log -> must be skipped in favor of brain transcripts
        store.log_usage("yi-new", "antigravity", ts, &Usage { input_tokens: 100, output_tokens: 40, cache_read_tokens: 300, ..Default::default() }, "/repo/alpha", "gemini-4", "conv-parent").unwrap();

        // Legacy session without transcript logs -> must still be counted from usage_log
        let mut s_old = session_info("yi-old", ToolKind::Antigravity, "/repo/alpha", Some("gemini-3"), None);
        s_old.external_id = Some("conv-legacy".into());
        store.save_session(&s_old).unwrap();
        store.log_usage("yi-old", "antigravity", ts, &Usage { input_tokens: 20, output_tokens: 10, ..Default::default() }, "/repo/alpha", "gemini-3", "conv-legacy").unwrap();

        let q = UsageQuery {
            cwd: Some("/repo/alpha".into()),
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_with_sources_and_agy(&store, &q, now, &[], Some(&brain)).unwrap();
        let tot = &v["totals"]["antigravity"];
        // parent (100) + sub (50) + legacy (20) = 170
        assert_eq!(tot["inputTokens"].as_u64(), Some(170));
        assert_eq!(tot["cacheReadTokens"].as_u64(), Some(450));
        assert_eq!(tot["outputTokens"].as_u64(), Some(70));
        // Sessions: conv-parent (includes conv-sub) + yi-old = 2
        assert_eq!(v["summary"]["sessions"].as_u64(), Some(2));
        assert_eq!(v["models"]["antigravity"]["gemini-4"].as_f64(), Some(440.0));
        assert_eq!(v["models"]["antigravity"]["gemini-4-flash"].as_f64(), Some(220.0));
        assert_eq!(v["models"]["antigravity"]["gemini-3"].as_f64(), Some(30.0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_log_preserves_model_and_cwd_across_model_switch_and_delete_and_deleted_worktree() {
        let root = test_dir("usage-snapshot");
        let claude_dir = root.join("claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("wt-sess.jsonl"),
            r#"{"type":"assistant","cwd":"/repo/main-wt","sessionId":"wt-sess","timestamp":"2026-11-11T10:00:00Z","requestId":"r1","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":150,"output_tokens":20}}}"#,
        ).unwrap();

        let store = Store::open_memory().unwrap();
        // Create & delete a managed worktree session: worktree_history keeps mapping /repo/main-wt -> /repo/main
        store.save_session(&session_info("s-wt", ToolKind::Claude, "/repo/main-wt", Some("claude-sonnet-4-6"), Some("/repo/main"))).unwrap();
        store.delete_session("s-wt").unwrap();

        // Kiro/Agy-style session switching model mid-session, then deleted
        let mut s_k = session_info("s-kiro", ToolKind::Kiro, "/repo/main", Some("model-a"), None);
        store.save_session(&s_k).unwrap();
        let ts = parse_iso("2026-11-11T12:00:00Z").unwrap();
        store.log_usage("s-kiro", "kiro", ts, &Usage { credits: 1.5, ..Default::default() }, "/repo/main", "model-a", "").unwrap();
        s_k.model = Some("model-b".into());
        store.save_session(&s_k).unwrap();
        store.log_usage("s-kiro", "kiro", ts + 1000, &Usage { credits: 2.5, ..Default::default() }, "/repo/main", "model-b", "").unwrap();
        store.delete_session("s-kiro").unwrap();

        let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 1] =
            [("claude", vec![claude_dir], parse_claude)];
        let q = UsageQuery {
            cwd: Some("/repo/main".into()),
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_with_sources(&store, &q, now, &sources).unwrap();
        assert_eq!(v["totals"]["claude"]["inputTokens"].as_u64(), Some(50));
        assert!((v["totals"]["kiro"]["credits"].as_f64().unwrap() - 4.0).abs() < 1e-6);
        assert_eq!(v["models"]["kiro"]["model-a"].as_f64(), Some(1.5));
        assert_eq!(v["models"]["kiro"]["model-b"].as_f64(), Some(2.5));
        assert_eq!(v["modelUnits"]["kiro"]["model-a"].as_str(), Some("credits"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mixed_model_units_separated() {
        let root = test_dir("mixed-units");
        let qoder_dir = root.join("qoder");
        std::fs::create_dir_all(&qoder_dir).unwrap();
        std::fs::write(
            qoder_dir.join("q1.jsonl"),
            [
                r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:00:00Z","message":{"id":"m1","model":"smodel","usage":{"input_tokens":0,"output_tokens":0,"credits":0.45,"billable":true,"request_id":"req-1"}}}"#,
                r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:05:00Z","message":{"id":"m2","model":"custom-byok","usage":{"input_tokens":300,"output_tokens":100,"credits":0.0,"request_id":"req-2"}}}"#,
            ].join("\n"),
        ).unwrap();

        let store = Store::open_memory().unwrap();
        let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 1] =
            [("qoder", vec![qoder_dir], parse_qoder)];
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_with_sources(&store, &q, now, &sources).unwrap();
        assert_eq!(v["modelUnits"]["qoder"]["Sonus"].as_str(), Some("credits"));
        assert_eq!(v["modelUnits"]["qoder"]["custom-byok"].as_str(), Some("tokens"));
        assert!((v["models"]["qoder"]["Sonus"].as_f64().unwrap() - 0.45).abs() < 1e-6);
        assert_eq!(v["models"]["qoder"]["custom-byok"].as_f64(), Some(400.0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn antigravity_partial_transcript_retains_earlier_db_usage_and_cross_day_subagent_keeps_cwd() {
        let root = test_dir("agy-partial-crossday");
        let brain = root.join("brain");

        // 1. Conversation has DB usage on Day 1 and transcript tokens starting Day 2
        let conv_split = brain.join("conv-split").join(".system_generated").join("logs");
        std::fs::create_dir_all(&conv_split).unwrap();
        let split_lines = r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T10:00:00Z","model":"gemini-4","input_tokens":80,"output_tokens":20,"cache_read_tokens":200}"#;
        std::fs::write(conv_split.join("transcript.jsonl"), format!("{split_lines}\n")).unwrap();

        // 2. Parent modified Day 1 spawned subagent whose transcript ran Day 2
        let p_logs = brain.join("conv-old-parent").join(".system_generated").join("logs");
        let c_logs = brain.join("conv-day2-sub").join(".system_generated").join("logs");
        std::fs::create_dir_all(&p_logs).unwrap();
        std::fs::create_dir_all(&c_logs).unwrap();
        let p_file = p_logs.join("transcript.jsonl");
        let p_lines = [
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-10T09:00:00Z","model":"gemini-4","input_tokens":10,"output_tokens":5}"#,
            r#"{"step_index":1,"type":"GENERIC","status":"DONE","created_at":"2026-11-10T09:00:05Z","content":"Created the following subagent:\n{\"conversationId\":\"conv-day2-sub\"}"}"#,
        ].join("\n");
        std::fs::write(&p_file, format!("{p_lines}\n")).unwrap();
        let old_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_millis(parse_iso("2026-11-10T09:00:10Z").unwrap() as u64);
        std::fs::OpenOptions::new().write(true).open(&p_file).unwrap().set_modified(old_mtime).unwrap();
        std::fs::write(
            c_logs.join("transcript.jsonl"),
            r#"{"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-11T12:00:00Z","model":"gemini-4","input_tokens":40,"output_tokens":10}"#,
        ).unwrap();

        let store = Store::open_memory().unwrap();
        let mut s_split = session_info("yi-split", ToolKind::Antigravity, "/repo/split", Some("gemini-4"), None);
        s_split.external_id = Some("conv-split".into());
        store.save_session(&s_split).unwrap();
        let day1_ts = parse_iso("2026-11-10T11:00:00Z").unwrap();
        let day2_db_ts = parse_iso("2026-11-11T10:00:05Z").unwrap();
        store.log_usage("yi-split", "antigravity", day1_ts, &Usage { input_tokens: 30, output_tokens: 15, ..Default::default() }, "/repo/split", "gemini-4", "conv-split").unwrap();
        store.log_usage("yi-split", "antigravity", day2_db_ts, &Usage { input_tokens: 80, output_tokens: 20, cache_read_tokens: 200, ..Default::default() }, "/repo/split", "gemini-4", "conv-split").unwrap();

        let mut s_old_p = session_info("yi-old-p", ToolKind::Antigravity, "/repo/alpha", Some("gemini-4"), None);
        s_old_p.external_id = Some("conv-old-parent".into());
        store.save_session(&s_old_p).unwrap();

        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();

        // Day 1 query on /repo/split preserves pre-transcript DB usage
        let q_day1 = UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-10".into()),
            cwd: Some("/repo/split".into()),
            ..Default::default()
        };
        let v_day1 = usage_with_sources_and_agy(&store, &q_day1, now, &[], Some(&brain)).unwrap();
        assert_eq!(v_day1["totals"]["antigravity"]["inputTokens"].as_u64(), Some(30));
        assert_eq!(v_day1["totals"]["antigravity"]["outputTokens"].as_u64(), Some(15));

        // All-time query on /repo/split combines Day 1 DB row + Day 2 transcript (no Day 2 DB double-count) as 1 session
        let q_split_all = UsageQuery {
            cwd: Some("/repo/split".into()),
            all: true,
            ..Default::default()
        };
        let v_split_all = usage_with_sources_and_agy(&store, &q_split_all, now, &[], Some(&brain)).unwrap();
        assert_eq!(v_split_all["totals"]["antigravity"]["inputTokens"].as_u64(), Some(110));
        assert_eq!(v_split_all["totals"]["antigravity"]["outputTokens"].as_u64(), Some(35));
        assert_eq!(v_split_all["totals"]["antigravity"]["cacheReadTokens"].as_u64(), Some(200));
        assert_eq!(v_split_all["summary"]["sessions"].as_u64(), Some(1));

        // Day 2 query on /repo/alpha still resolves older parent's cwd for today's subagent
        let q_day2_alpha = UsageQuery {
            from: Some("2026-11-11".into()),
            to: Some("2026-11-11".into()),
            cwd: Some("/repo/alpha".into()),
            ..Default::default()
        };
        let v_day2_alpha = usage_with_sources_and_agy(&store, &q_day2_alpha, now, &[], Some(&brain)).unwrap();
        assert_eq!(v_day2_alpha["totals"]["antigravity"]["inputTokens"].as_u64(), Some(40));
        assert_eq!(v_day2_alpha["totals"]["antigravity"]["outputTokens"].as_u64(), Some(10));
        assert_eq!(v_day2_alpha["summary"]["sessions"].as_u64(), Some(1));

        let _ = std::fs::remove_dir_all(&root);
    }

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
        let root = test_dir("pi-dedupe");
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let f1 = sessions.join("s1.jsonl");
        let f2 = sessions.join("s2.jsonl");
        let f_fork = sessions.join("s1_fork.jsonl");
        let s1_line = r#"{"type":"message","id":"deadbeef","parentId":null,"timestamp":"2026-12-11T07:00:02.000Z","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","usage":{"input":100,"output":20,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.01}},"timestamp":1796972402000}}"#;
        let s2_line = r#"{"type":"message","id":"deadbeef","parentId":null,"timestamp":"2026-12-11T08:00:02.000Z","message":{"role":"assistant","provider":"openai","model":"gpt-6.2-sol","usage":{"input":200,"output":30,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.02}},"timestamp":1796976002000}}"#;
        std::fs::write(
            &f1,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-1\",\"cwd\":\"/repo/pi\"}}\n{s1_line}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            &f2,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-2\",\"cwd\":\"/repo/pi\"}}\n{s2_line}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            &f_fork,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-1-fork\",\"cwd\":\"/repo/pi\"}}\n{s1_line}\n"
            ),
        )
        .unwrap();

        let store = Store::open(&root.join("yi.db")).unwrap();
        let q = UsageQuery { all: true, ..Default::default() };
        let sources: &[(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile)] =
            &[("pi", vec![sessions], parse_pi)];
        let v = usage_with_sources_and_extras(&store, &q, 1796980000000, sources, None, None).unwrap();
        assert_eq!(v["totals"]["pi"]["inputTokens"].as_u64(), Some(300));
        assert_eq!(v["totals"]["pi"]["outputTokens"].as_u64(), Some(50));
        assert!((v["totals"]["pi"]["costUsd"].as_f64().unwrap() - 0.03).abs() < 1e-6);
        assert_eq!(v["summary"]["messages"].as_u64(), Some(2));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_v2_sqlite_usage_aggregates_without_double_counting() {
        let root = test_dir("opencode-db");
        let db = root.join("opencode.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        let ts = 1796973380000i64;
        con.execute_batch(&format!(
            r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
            INSERT INTO session_v2 VALUES ('ses_1', '/repo/oc');
            INSERT INTO session_message VALUES ('m1', 'ses_1', 'assistant', {ts}, '{{"model":{{"id":"deepseek-v4.1-flash-free","providerID":"opencode"}},"cost":0.02,"tokens":{{"input":300,"output":40,"reasoning":10,"cache":{{"read":100,"write":5}}}}}}');
            "#
        ))
        .unwrap();
        drop(con);

        let store = Store::open(&root.join("yi.db")).unwrap();
        store
            .log_usage(
                "s-oc",
                "opencode",
                ts,
                &Usage {
                    input_tokens: 300,
                    output_tokens: 50,
                    cache_read_tokens: 100,
                    cache_write_tokens: 5,
                    cost_usd: 0.02,
                    credits: 0.0,
                },
                "/repo/oc",
                "opencode/deepseek-v4.1-flash-free",
                "ses_1",
            )
            .unwrap();
        let q = UsageQuery { all: true, ..Default::default() };
        let v = usage_with_sources_and_extras(&store, &q, ts + 60_000, &[], None, Some(&db)).unwrap();
        assert_eq!(v["totals"]["opencode"]["inputTokens"].as_u64(), Some(300));
        assert_eq!(v["totals"]["opencode"]["outputTokens"].as_u64(), Some(50));
        assert_eq!(v["totals"]["opencode"]["cacheReadTokens"].as_u64(), Some(100));
        assert_eq!(v["totals"]["opencode"]["cacheWriteTokens"].as_u64(), Some(5));
        assert!((v["totals"]["opencode"]["costUsd"].as_f64().unwrap() - 0.02).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&root);
    }
}
