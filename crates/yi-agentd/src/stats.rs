//! Generic usage statistics aggregation framework (by day, by agent, date range, and project).
//!
//! Each concrete AI agent implements `AgentStatsSource::collect_local_usage` inside
//! `crates/yi-agentd/src/agents/<name>/stats.rs`. Agents without local log files return `None`
//! and automatically fall back to Yi Console's daemon-side `usage_log` table.
//!
//! Production code in this module MUST remain 100% free of concrete AI agent branches or parsers
//! (guarded by `stats::tests::stats_core_contains_zero_concrete_agent_branches`).

use crate::store::Store;
use crate::util::{day_of, day_start_ms, now_ms};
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

/// One parsed usage record from an agent's local logs or database.
#[derive(Clone)]
pub(crate) struct Rec {
    pub(crate) ts: i64,
    pub(crate) model: String,
    pub(crate) usage: Usage,
    /// Optional deduplication key across multi-block streamed messages or account-switch copies.
    pub(crate) key: Option<String>,
    /// True for assistant responses (false for standalone credit-usage / compaction side records).
    pub(crate) is_message: bool,
}

#[derive(Clone)]
pub(crate) struct ParsedFile {
    pub(crate) cwd: String,
    pub(crate) session_id: String,
    pub(crate) recs: Vec<Rec>,
    pub(crate) child_conv_ids: Vec<String>,
}

/// Parsed log files: `(mtime, size, parsed)`; not reread if the file hasn't changed.
type Cache = HashMap<PathBuf, (SystemTime, u64, Arc<ParsedFile>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

pub(crate) fn cached_with_sid(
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
    let default_sid = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    cached_with_sid(path, default_sid, parse)
}

pub(crate) fn u(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

pub(crate) fn usage_tokens(us: &Usage) -> u64 {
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

pub(crate) fn push_deduped(recs: &mut Vec<Rec>, key_idx: &mut HashMap<String, usize>, r: Rec) {
    if let Some(k) = &r.key {
        if let Some(&idx) = key_idx.get(k) {
            merge_rec(&mut recs[idx], r);
            return;
        }
        key_idx.insert(k.clone(), recs.len());
    }
    recs.push(r);
}

pub(crate) fn parsed_session_usage_map(pf: ParsedFile) -> HashMap<String, Usage> {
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

/// Files modified before `since` cannot contain records from that period.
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

pub(crate) fn normalize_cwd(p: &str) -> String {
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

pub(crate) fn cwd_key(p: &str) -> String {
    let n = normalize_cwd(p);
    if cfg!(windows) || is_win_path(&n) {
        n.replace('\\', "/").to_lowercase()
    } else {
        n
    }
}

pub(crate) fn resolve_project_cwd(raw_cwd: &str, wt_map: &HashMap<String, String>) -> String {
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

pub(crate) fn resolve_root_conv(id: &str, child_to_parent: &HashMap<String, String>) -> String {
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

/// Shared query context passed to `AgentStatsSource::collect_local_usage`.
pub struct LocalUsageContext<'a> {
    pub store: &'a Store,
    pub since_ms: i64,
    pub until_ms: Option<i64>,
    pub wt_map: &'a HashMap<String, String>,
}

/// Usage records collected from an agent's local logs or local database.
pub struct LocalUsageBatch {
    pub items: Vec<(Rec, String, String)>,
    /// For agents with partial local transcript coverage, earliest covered timestamp
    /// per external session id so older store rows are not double-counted.
    pub partial_first_ts: HashMap<String, i64>,
}

/// Shared collector for JSONL log-directory agents.
pub(crate) fn collect_jsonl_roots(
    roots: &[PathBuf],
    parse: fn(&str, &str) -> ParsedFile,
    ctx: &LocalUsageContext<'_>,
) -> Option<LocalUsageBatch> {
    let existing: Vec<PathBuf> = roots.iter().filter(|r| r.is_dir()).cloned().collect();
    if existing.is_empty() {
        return None;
    }
    let mut items = vec![];
    for root in existing {
        for f in recent_files(&root, ctx.since_ms) {
            let pf = cached(&f, parse);
            let proj_cwd = resolve_project_cwd(&pf.cwd, ctx.wt_map);
            for r in pf.recs.iter() {
                items.push((r.clone(), proj_cwd.clone(), pf.session_id.clone()));
            }
        }
    }
    Some(LocalUsageBatch {
        items,
        partial_first_ts: HashMap::new(),
    })
}

/// Collect token/cost usage across all registered AI agents via `AgentStatsSource::collect_local_usage`,
/// falling back to daemon `usage_log` rows for agents without local logs (or uncovered windows).
pub fn usage_with_registry(
    store: &Store,
    registry: &crate::agents::AgentRegistry,
    q: &UsageQuery,
) -> anyhow::Result<Value> {
    usage_with_registry_at(store, registry, q, now_ms())
}

fn usage_with_registry_at(
    store: &Store,
    registry: &crate::agents::AgentRegistry,
    q: &UsageQuery,
    now: i64,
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

    let ctx = LocalUsageContext {
        store,
        since_ms,
        until_ms,
        wt_map: &wt_map,
    };

    let mut agg = Agg::default();
    let mut from_logs: Vec<String> = vec![];
    let mut partial_first_ts_by_agent: HashMap<String, HashMap<String, i64>> = HashMap::new();
    let mut project_weights: HashMap<String, (String, f64)> = HashMap::new();
    let mut active_sessions: HashSet<(String, String)> = HashSet::new();
    let mut messages: u64 = 0;

    for agent in registry.builtins() {
        let Some(stats_src) = agent.stats() else {
            continue;
        };
        let Some(batch) = stats_src.collect_local_usage(&ctx) else {
            continue;
        };
        let agent_key = agent.id().as_str().to_string();
        if !batch.partial_first_ts.is_empty() {
            partial_first_ts_by_agent.insert(agent_key.clone(), batch.partial_first_ts);
        }
        from_logs.push(agent_key.clone());
        collect_tool_records(
            &agent_key,
            batch.items,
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

    finalize_usage(
        store,
        registry,
        q,
        since_ms,
        until_ms,
        range_val,
        want_cwd.as_deref(),
        &wt_map,
        agg,
        from_logs,
        partial_first_ts_by_agent,
        project_weights,
        active_sessions,
        messages,
    )
}

#[allow(clippy::too_many_arguments)]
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
        let cwd_matches =
            want_cwd.map_or(true, |want| !proj_cwd.is_empty() && cwd_key(&proj_cwd) == want);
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

#[allow(clippy::too_many_arguments)]
fn finalize_usage(
    store: &Store,
    stats_registry: &crate::agents::AgentRegistry,
    q: &UsageQuery,
    since_ms: i64,
    until_ms: Option<i64>,
    range_val: Value,
    want_cwd: Option<&str>,
    wt_map: &HashMap<String, String>,
    mut agg: Agg,
    from_logs: Vec<String>,
    partial_first_ts_by_agent: HashMap<String, HashMap<String, i64>>,
    mut project_weights: HashMap<String, (String, f64)>,
    mut active_sessions: HashSet<(String, String)>,
    mut messages: u64,
) -> anyhow::Result<Value> {
    // Yi Console's own records: consult AgentStatsSource to decide whether local logs already cover
    // tokens/cost (full or partial transcript window) vs falling back to `usage_log` rows.
    const PARTIAL_LOG_COVER_SKEW_MS: i64 = 60_000;
    let default_settings = yi_proto::DaemonSettings::default();
    let mut non_log_rows: HashMap<String, u64> = HashMap::new();
    for row in store.usage_rows_range(since_ms, until_ms)? {
        let proj_cwd = resolve_project_cwd(&row.cwd, wt_map);
        let cwd_matches =
            want_cwd.map_or(true, |want| !proj_cwd.is_empty() && cwd_key(&proj_cwd) == want);

        let agent_stats = stats_registry
            .resolve_raw(&row.tool, None, &default_settings)
            .and_then(|a| {
                a.stats().map(|s| {
                    (
                        s.uses_partial_transcript_coverage(),
                        s.records_usd_cost_in_local_logs(),
                    )
                })
            });
        let partial_coverage = agent_stats.is_some_and(|(partial, _)| partial);
        let logs_include_cost = agent_stats.is_some_and(|(_, cost)| cost);

        let covered_by_logs = if partial_coverage {
            !row.external_id.is_empty()
                && partial_first_ts_by_agent
                    .get(&row.tool)
                    .and_then(|m| m.get(&row.external_id))
                    .is_some_and(|&first_ts| {
                        row.ts >= first_ts.saturating_sub(PARTIAL_LOG_COVER_SKEW_MS)
                    })
        } else {
            from_logs.iter().any(|t| t == &row.tool)
        };
        if covered_by_logs {
            if logs_include_cost || row.usage.cost_usd == 0.0 || !cwd_matches {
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
        let active_sid = if partial_coverage && !row.external_id.is_empty() {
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
        .map(|((day, tool), usage)| json!({"day": day, "agent": tool, "tool": tool, "usage": usage}))
        .collect();

    let summary = json!({
        "sessions": active_sessions.len() as u64,
        "messages": messages,
        "activeDays": active_days_count,
        "cacheHitRate": cache_hit_rate,
        "topModel": top_model.as_ref().map(|(_, m, _)| m.as_str()),
        "topModelAgent": top_model.as_ref().map(|(t, _, _)| t.as_str()),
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
pub(crate) fn usage_from_batches<F>(
    store: &Store,
    q: &UsageQuery,
    now: i64,
    collect_fn: F,
) -> anyhow::Result<Value>
where
    F: FnOnce(&LocalUsageContext<'_>) -> Vec<(String, LocalUsageBatch)>,
{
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

    let ctx = LocalUsageContext {
        store,
        since_ms,
        until_ms,
        wt_map: &wt_map,
    };
    let mut agg = Agg::default();
    let mut from_logs: Vec<String> = vec![];
    let mut partial_first_ts_by_agent: HashMap<String, HashMap<String, i64>> = HashMap::new();
    let mut project_weights: HashMap<String, (String, f64)> = HashMap::new();
    let mut active_sessions: HashSet<(String, String)> = HashSet::new();
    let mut messages: u64 = 0;

    for (agent_key, batch) in collect_fn(&ctx) {
        if !batch.partial_first_ts.is_empty() {
            partial_first_ts_by_agent.insert(agent_key.clone(), batch.partial_first_ts);
        }
        from_logs.push(agent_key.clone());
        collect_tool_records(
            &agent_key,
            batch.items,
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

    let stats_registry = crate::agents::AgentRegistry::new(false);
    finalize_usage(
        store,
        &stats_registry,
        q,
        since_ms,
        until_ms,
        range_val,
        want_cwd.as_deref(),
        &wt_map,
        agg,
        from_logs,
        partial_first_ts_by_agent,
        project_weights,
        active_sessions,
        messages,
    )
}

#[cfg(test)]
pub(crate) fn test_session_info(
    id: &str,
    tool: yi_proto::ToolKind,
    cwd: &str,
    model: Option<&str>,
    repo_root: Option<&str>,
) -> yi_proto::SessionInfo {
    yi_proto::SessionInfo {
        id: id.into(),
        agent: None,
        tool,
        mode: yi_proto::SessionMode::Structured,
        cwd: cwd.into(),
        title: id.into(),
        title_auto: false,
        status: yi_proto::SessionStatus::Idle,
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
        collab: None,
        worktree: repo_root.map(|r| yi_proto::SessionWorktree {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::parse_iso;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    use yi_proto::{Event, EventBody, ToolKind};

    fn test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("yi-stats-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn stats_core_contains_zero_concrete_agent_branches() {
        let full = include_str!("stats.rs").replace("\r\n", "\n");
        let (prod, _) = full
            .split_once("\n#[cfg(test)]\nmod tests")
            .expect("stats.rs has #[cfg(test)] mod tests");
        assert!(
            prod.lines().count() > 850,
            "stats.rs guard must cover full production code past inline test helpers"
        );
        for forbidden in [
            "ToolKind::",
            "agent_ids::",
            "parse_claude",
            "parse_codex",
            "parse_qoder",
            "parse_codebuddy",
            "parse_antigravity",
            "parse_pi",
            "read_opencode",
            "qoder_session_usage",
            "codebuddy_session_usage",
            "collect_antigravity_usage",
            "collect_opencode_usage",
            "\"claude\"",
            "\"codex\"",
            "\"cursor\"",
            "\"kiro\"",
            "\"qoder\"",
            "\"codebuddy\"",
            "\"antigravity\"",
            "\"opencode\"",
            "\"pi\"",
        ] {
            assert!(
                !prod.contains(forbidden),
                "stats.rs production code must not contain concrete agent reference `{forbidden}`"
            );
        }
    }

    #[test]
    fn custom_range_all_cwd_filter_and_summary() {
        let root = test_dir("range-cwd");
        let claude_dir = root.join("claude");
        std::fs::create_dir_all(&claude_dir).unwrap();

        let f1 = claude_dir.join("s-alpha.jsonl");
        let mut h1 = std::fs::File::create(&f1).unwrap();
        writeln!(
            h1,
            r#"{{"type":"assistant","cwd":"/repo/alpha/","sessionId":"s-alpha","timestamp":"2026-11-10T10:00:00Z","requestId":"r1","message":{{"id":"m1","model":"claude-opus-4-6","usage":{{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":400,"output_tokens":50}}}}}}"#
        )
        .unwrap();
        writeln!(
            h1,
            r#"{{"type":"assistant","cwd":"/repo/alpha","sessionId":"s-alpha","timestamp":"2026-11-12T10:00:00Z","requestId":"r2","message":{{"id":"m2","model":"claude-opus-4-6","usage":{{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":400,"output_tokens":50}}}}}}"#
        )
        .unwrap();

        let f2 = claude_dir.join("s-wt.jsonl");
        let mut h2 = std::fs::File::create(&f2).unwrap();
        writeln!(
            h2,
            r#"{{"type":"assistant","cwd":"/repo/alpha-wt","sessionId":"s-wt","timestamp":"2026-11-11T10:00:00Z","requestId":"r3","message":{{"id":"m3","model":"claude-sonnet-4-6","usage":{{"input_tokens":50,"cache_creation_input_tokens":0,"cache_read_input_tokens":150,"output_tokens":20}}}}}}"#
        )
        .unwrap();

        let store = Store::open_memory().unwrap();
        store
            .save_session(&test_session_info(
                "s-wt-yi",
                ToolKind::Claude,
                "/repo/alpha-wt",
                Some("claude-sonnet-4-6"),
                Some("/repo/alpha"),
            ))
            .unwrap();
        store
            .save_session(&test_session_info(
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

        let roots = vec![claude_dir.clone()];
        let now = parse_iso("2026-11-27T08:00:00Z").unwrap();
        let run = |q: &UsageQuery| {
            usage_from_batches(&store, q, now, |ctx| {
                collect_jsonl_roots(&roots, crate::agents::claude::stats::parse_claude, ctx)
                    .map(|b| vec![("claude".to_string(), b)])
                    .unwrap_or_default()
            })
            .unwrap()
        };

        let v1 = run(&UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-11".into()),
            ..Default::default()
        });
        assert_eq!(v1["daily"].as_array().unwrap().len(), 3);
        assert_eq!(v1["summary"]["sessions"].as_u64(), Some(3));
        assert_eq!(v1["summary"]["messages"].as_u64(), Some(4));
        assert_eq!(v1["summary"]["activeDays"].as_u64(), Some(2));
        assert_eq!(v1["summary"]["topModel"].as_str(), Some("gemini-4"));
        assert_eq!(v1["projects"].as_array().unwrap().len(), 2);

        let v2 = run(&UsageQuery {
            from: Some("2026-11-10".into()),
            to: Some("2026-11-12".into()),
            cwd: Some("/repo/alpha".into()),
            ..Default::default()
        });
        assert_eq!(v2["projects"].as_array().unwrap().len(), 2);
        assert_eq!(v2["summary"]["sessions"].as_u64(), Some(2));
        assert_eq!(v2["summary"]["messages"].as_u64(), Some(3));
        assert_eq!(v2["summary"]["activeDays"].as_u64(), Some(3));
        assert_eq!(v2["totals"]["antigravity"], Value::Null);
        assert_eq!(v2["summary"]["topModel"].as_str(), Some("claude-opus-4-6"));
        let hit = v2["summary"]["cacheHitRate"].as_f64().unwrap();
        assert!((hit - 950.0 / 1200.0).abs() < 1e-6);

        let v3 = run(&UsageQuery {
            all: true,
            ..Default::default()
        });
        assert_eq!(v3["range"]["all"].as_bool(), Some(true));
        assert_eq!(v3["summary"]["sessions"].as_u64(), Some(3));
        assert_eq!(v3["summary"]["activeDays"].as_u64(), Some(3));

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
        )
        .unwrap();

        let store = Store::open_memory().unwrap();
        store
            .save_session(&test_session_info(
                "s-wt",
                ToolKind::Claude,
                "/repo/main-wt",
                Some("claude-sonnet-4-6"),
                Some("/repo/main"),
            ))
            .unwrap();
        store.delete_session("s-wt").unwrap();

        let mut s_k = test_session_info("s-kiro", ToolKind::Kiro, "/repo/main", Some("model-a"), None);
        store.save_session(&s_k).unwrap();
        let ts = parse_iso("2026-11-11T12:00:00Z").unwrap();
        store
            .log_usage("s-kiro", "kiro", ts, &Usage { credits: 1.5, ..Default::default() }, "/repo/main", "model-a", "")
            .unwrap();
        s_k.model = Some("model-b".into());
        store.save_session(&s_k).unwrap();
        store
            .log_usage("s-kiro", "kiro", ts + 1000, &Usage { credits: 2.5, ..Default::default() }, "/repo/main", "model-b", "")
            .unwrap();
        store.delete_session("s-kiro").unwrap();

        let roots = vec![claude_dir];
        let q = UsageQuery {
            cwd: Some("/repo/main".into()),
            all: true,
            ..Default::default()
        };
        let now = parse_iso("2026-11-12T00:00:00Z").unwrap();
        let v = usage_from_batches(&store, &q, now, |ctx| {
            collect_jsonl_roots(&roots, crate::agents::claude::stats::parse_claude, ctx)
                .map(|b| vec![("claude".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        assert_eq!(v["totals"]["claude"]["inputTokens"].as_u64(), Some(50));
        assert!((v["totals"]["kiro"]["credits"].as_f64().unwrap() - 4.0).abs() < 1e-6);
        assert_eq!(v["models"]["kiro"]["model-a"].as_f64(), Some(1.5));
        assert_eq!(v["models"]["kiro"]["model-b"].as_f64(), Some(2.5));
        assert_eq!(v["modelUnits"]["kiro"]["model-a"].as_str(), Some("credits"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
