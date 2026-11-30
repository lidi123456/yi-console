//! Usage statistics: aggregated by day, by tool, and optionally by date range and project.
//!
//! Claude Code, Codex, Qoder, and CodeBuddy log the tokens/credits of every request locally
//! (`~/.claude/projects`, `~/.codex/sessions`, `~/.qoder/projects`, `~/.codebuddy/projects`), including direct
//! terminal use, so for these four tools the logs are authoritative; sessions run through Yi Console write
//! those logs too and aren't counted twice. Cursor / Kiro / Antigravity keep no local records we scan,
//! so Yi Console's own `usage_log` (joined with `sessions`) is used.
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
}

/// Parsed log files: (mtime, size, parsed); not reread if the file hasn't changed
type Cache = HashMap<PathBuf, (SystemTime, u64, Arc<ParsedFile>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn cached(path: &Path, parse: fn(&str, &str) -> ParsedFile) -> Arc<ParsedFile> {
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
    let default_sid = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let parsed = Arc::new(parse(&text, &default_sid));
    if let Some((mt, len)) = stamp {
        CACHE
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(path.to_path_buf(), (mt, len, parsed.clone()));
    }
    parsed
}

fn u(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn usage_tokens(us: &Usage) -> u64 {
    us.input_tokens + us.output_tokens + us.cache_read_tokens + us.cache_write_tokens
}

fn parse_claude(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = vec![];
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
        recs.push(Rec {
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
        });
    }
    ParsedFile {
        cwd,
        session_id,
        recs,
    }
}

/// Codex token_count events carry cumulative totals; the difference between consecutive ones is this request's usage
fn parse_codex(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = vec![];
    let mut model = String::new();
    let mut cwd = String::new();
    let mut session_id = default_sid.to_string();
    let mut prev: Option<(u64, u64, u64)> = None;
    for line in text.lines() {
        let tc = line.contains("\"token_count\"");
        let turn_ctx = line.contains("\"turn_context\"");
        let sess_meta = (cwd.is_empty() || session_id == default_sid) && line.contains("\"session_meta\"");
        if !tc && !turn_ctx && !sess_meta {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let p = &v["payload"];
        if v["type"] == "session_meta" {
            if let Some(id) = p["id"].as_str().filter(|s| !s.is_empty()) {
                session_id = id.to_string();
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
        );
        let base = match prev {
            // A smaller total means a different thread (context compaction etc.), so start over
            Some(b) if cur.0 >= b.0 && cur.2 >= b.2 => b,
            _ => (0, 0, 0),
        };
        prev = Some(cur);
        let (input, cached, output) = (
            cur.0 - base.0,
            cur.1.saturating_sub(base.1),
            cur.2 - base.2,
        );
        if input == 0 && output == 0 {
            continue;
        }
        recs.push(Rec {
            ts,
            model: model.clone(),
            key: None,
            is_message: true,
            usage: Usage {
                // OpenAI's input_tokens includes the cached part
                input_tokens: input.saturating_sub(cached),
                output_tokens: output,
                cache_read_tokens: cached,
                cache_write_tokens: u(&t["cache_write_input_tokens"]).min(input),
                cost_usd: 0.0,
                credits: 0.0,
            },
        });
    }
    ParsedFile {
        cwd,
        session_id,
        recs,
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
        recs.push(Rec {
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
        });
    }
    ParsedFile {
        cwd,
        session_id,
        recs,
    }
}

/// CodeBuddy session logs: providerData.rawUsage of assistant messages records both tokens and credits
fn parse_codebuddy(text: &str, default_sid: &str) -> ParsedFile {
    let mut recs = vec![];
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
            recs.push(Rec {
                ts,
                model: String::new(),
                key,
                is_message: false,
                usage: Usage {
                    credits,
                    ..Default::default()
                },
            });
            continue;
        }
        if v["type"] != "message" || v["role"] != "assistant" || pd["agent"] == "compact" {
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
        ]);
        let cache_write_tokens = first_pos(&[
            &ru["cache_creation_input_tokens"],
            &ru["cacheCreationInputTokens"],
            &ru["prompt_cache_write_tokens"],
        ]);
        // prompt_tokens includes the cached part (same as the OpenAI format)
        let has_prompt = ru.get("prompt_tokens").is_some()
            || ru.get("prompt_tokens_details").is_some()
            || ru.get("prompt_cache_hit_tokens").is_some();
        let input_tokens = if has_prompt {
            raw_in
                .saturating_sub(cache_read_tokens)
                .saturating_sub(cache_write_tokens)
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
        recs.push(Rec {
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
        });
    }
    ParsedFile {
        cwd,
        session_id,
        recs,
    }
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
    models: BTreeMap<String, BTreeMap<String, f64>>,
}

impl Agg {
    fn add(&mut self, tool: &str, day: String, model: &str, us: &Usage) {
        self.by_day.entry((day, tool.to_string())).or_default().add(us);
        self.totals.entry(tool.to_string()).or_default().add(us);
        if !model.is_empty() {
            let tokens = usage_tokens(us);
            let v = if tokens > 0 { tokens as f64 } else { us.credits };
            if v > 0.0 {
                *self
                    .models
                    .entry(tool.to_string())
                    .or_default()
                    .entry(model.to_string())
                    .or_default() += v;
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

pub fn usage(store: &Store, q: &UsageQuery) -> anyhow::Result<Value> {
    let sources: [(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile); 4] = [
        ("claude", crate::history::claude_roots(), parse_claude),
        ("codex", crate::history::codex_roots(), parse_codex),
        ("qoder", crate::history::qoder_roots(), parse_qoder),
        ("codebuddy", vec![crate::history::codebuddy_root()], parse_codebuddy),
    ];
    usage_with_sources(store, q, now_ms(), &sources)
}

fn usage_with_sources(
    store: &Store,
    q: &UsageQuery,
    now: i64,
    sources: &[(&str, Vec<PathBuf>, fn(&str, &str) -> ParsedFile)],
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
        let mut seen = HashSet::new();
        for root in existing {
            for f in recent_files(&root, since_ms) {
                let pf = cached(&f, parse);
                let proj_cwd = resolve_project_cwd(&pf.cwd, &wt_map);
                let cwd_matches = want_cwd
                    .as_ref()
                    .map_or(true, |want| !proj_cwd.is_empty() && cwd_key(&proj_cwd) == *want);

                for r in pf.recs.iter() {
                    if r.ts < since_ms || until_ms.map_or(false, |u| r.ts >= u) {
                        continue;
                    }
                    if let Some(k) = &r.key {
                        if !seen.insert(k.clone()) {
                            continue;
                        }
                    }
                    add_project_weight(&mut project_weights, &proj_cwd, &r.usage);
                    if !cwd_matches {
                        continue;
                    }
                    agg.add(tool, day_of(r.ts, q.tz_offset_min), &r.model, &r.usage);
                    if !pf.session_id.is_empty() {
                        active_sessions.insert((tool.to_string(), pf.session_id.clone()));
                    }
                    if r.is_message {
                        messages += 1;
                    }
                }
            }
        }
    }

    // Yi Console's own records: for tools whose logs already include tokens and credits, take only cost (Claude);
    // take everything for the rest (Antigravity, Kiro, Cursor).
    let mut non_log_rows: HashMap<String, u64> = HashMap::new();
    for row in store.usage_rows_range(since_ms, until_ms)? {
        let proj_cwd = resolve_project_cwd(&row.cwd, &wt_map);
        let cwd_matches = want_cwd
            .as_ref()
            .map_or(true, |want| !proj_cwd.is_empty() && cwd_key(&proj_cwd) == *want);

        if from_logs.contains(&row.tool.as_str()) {
            if row.usage.cost_usd == 0.0 || !cwd_matches {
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
        active_sessions.insert((row.tool.clone(), row.session_id.clone()));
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

    let mut top_model: Option<(String, String, f64)> = None;
    for (tool, models) in &agg.models {
        let tool_has_tokens = agg
            .totals
            .get(tool)
            .map(|us| usage_tokens(us) > 0)
            .unwrap_or(false);
        if has_any_tokens && !tool_has_tokens {
            continue;
        }
        for (model, &val) in models {
            if val <= 0.0 {
                continue;
            }
            if top_model
                .as_ref()
                .map_or(true, |(_, _, best)| val > *best)
            {
                top_model = Some((tool.clone(), model.clone(), val));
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
        "models": agg.models,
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
            side_chat: false,
            synced_users: None,
            auto_resume: None,
            auto_resume_paused: None,
            limit_hits: 0,
            computer_use: false,
            browser_use: false,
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
        }
    }

    #[test]
    fn claude_dedupe_fields() {
        let line = r#"{"type":"assistant","cwd":"/repo/a","sessionId":"sess-1","timestamp":"2026-10-27T12:27:05.677Z","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":20,"output_tokens":30}}}"#;
        let text = format!("{line}\n{line}\n");
        let pf = parse_claude(&text, "file-stem");
        assert_eq!(pf.cwd, "/repo/a");
        assert_eq!(pf.session_id, "sess-1");
        assert_eq!(pf.recs.len(), 2);
        assert_eq!(pf.recs[0].key.as_deref(), Some("m1:r1"));
        assert_eq!(pf.recs[0].usage.cache_read_tokens, 20);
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
}
