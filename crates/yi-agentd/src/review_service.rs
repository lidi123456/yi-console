//! Backend AI code review orchestration, structured finding parsing, and SQLite-backed state.
//!
//! Shared by the unified `yi_console` MCP gateway (`review.*` actions) and daemon RPCs
//! (`review.start`, `review.findings.get`, `review.finding.resolve`), giving desktop, web,
//! mobile, and AI callers a single source of truth for cross-tool code reviews.

use crate::hub::{CreateParams, Hub};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use yi_proto::{
    error_codes, methods, AgentId, AgentInfo, AppError, Event, EventBody, ReviewFinding,
    ReviewFindingDisposition, ReviewMeta, SessionInfo, SessionMode, SessionStatus, ToolKind,
};

const PREFED_MAX_FILES: usize = 25;
const PREFED_MAX_LINES: u64 = 1_200;
const PREFED_MAX_CHARS: usize = 55_000;
const MAX_ACTIVE_REVIEWS_PER_PARENT: usize = 2;

#[derive(Debug, Clone)]
pub struct FindingRef {
    pub finding_id: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub title: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReviewSnapshot {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub status: SessionStatus,
    pub agent: String,
    pub tool: ToolKind,
    pub model: Option<String>,
    pub round: u32,
    pub prose: String,
    pub has_structured: bool,
    /// Origin of the authoritative structured snapshot: `"submitted"`, `"parsed"`, or `"none"`.
    pub source: &'static str,
    /// Timestamp (ms) of the authoritative snapshot.
    pub snapshot_ts: i64,
    /// Session event sequence watermark at snapshot time.
    pub snapshot_seq: i64,
    pub findings: Vec<ReviewFinding>,
    pub dispositions: HashMap<String, ReviewFindingDisposition>,
    pub threads: HashMap<String, Vec<Value>>,
    pub meta: Option<ReviewMeta>,
}

/// Requested reviewer agent target for [`StartReviewInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewTarget {
    /// Specific AI agent ID (built-in or `acp:<slug>`).
    Agent(AgentId),
    /// Legacy bare `"acp"` without a slug: auto-pick an available custom ACP agent.
    AnyCustomAcp,
    /// Explicitly passed non-AI session kind (e.g. `"shell"`, `"files"`, `"browser"`),
    /// preserved so `start_review` emits the structured `review.toolUnsupported` error.
    Unsupported(String),
}

#[derive(Debug, Clone, Default)]
pub struct StartReviewInput {
    pub parent_session_id: String,
    /// uncommitted | branch | commits | range (defaults to "uncommitted")
    pub scope: Option<String>,
    /// all | tracked | staged
    pub uncommitted_filter: Option<String>,
    pub base: Option<String>,
    pub target: Option<String>,
    pub include_uncommitted: Option<bool>,
    pub commits: Vec<String>,
    pub range: Option<String>,
    pub excluded_files: Vec<String>,
    pub agent: Option<ReviewTarget>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub account_id: Option<String>,
    pub permission_mode: Option<String>,
    pub focus: Option<String>,
    /// True when initiated programmatically by an AI agent via `console_mcp`.
    pub ai_dispatched: bool,
    /// Whether the review side chat inherits parent `client_mcp` entries (`None` defaults to `true`).
    pub inherit_parent_client_mcp: Option<bool>,
}

/// Normalize a file path emitted by an AI reviewer into repo-relative forward-slash form.
pub fn normalize_review_path(raw: &str, known_files: &[String], cwd: Option<&str>) -> Option<String> {
    let mut p = raw.trim().replace('\\', "/");
    if p.is_empty() {
        return None;
    }
    if (p.starts_with('`') && p.ends_with('`'))
        || (p.starts_with('"') && p.ends_with('"'))
        || (p.starts_with('\'') && p.ends_with('\''))
    {
        if p.len() >= 2 {
            p = p[1..p.len() - 1].trim().to_string();
        }
    }
    if let Some((path_part, _line)) = split_path_line_suffix(&p) {
        p = path_part.to_string();
    }
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_string();
    }
    if let Some(c) = cwd {
        let clean_cwd = c.replace('\\', "/").trim_end_matches('/').to_string();
        if !clean_cwd.is_empty() {
            let prefix = format!("{clean_cwd}/");
            if let Some(rest) = p.strip_prefix(&prefix) {
                p = rest.to_string();
            }
        }
    }
    if !known_files.is_empty() {
        let known_norm: Vec<String> = known_files
            .iter()
            .map(|k| k.replace('\\', "/").trim_start_matches("./").to_string())
            .collect();
        let known_set: HashSet<&str> = known_norm.iter().map(String::as_str).collect();
        if known_set.contains(p.as_str()) {
            return Some(p);
        }
        if let Some(stripped) = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")) {
            if known_set.contains(stripped) {
                return Some(stripped.to_string());
            }
        }
        let stripped_lead = p.trim_start_matches('/');
        if known_set.contains(stripped_lead) {
            return Some(stripped_lead.to_string());
        }
        let suffix_matches: Vec<&String> = known_norm
            .iter()
            .filter(|k| {
                k.ends_with(&format!("/{stripped_lead}"))
                    || stripped_lead.ends_with(&format!("/{k}"))
            })
            .collect();
        if suffix_matches.len() == 1 {
            return Some(suffix_matches[0].clone());
        }
    }
    if p.is_empty() {
        None
    } else {
        Some(p)
    }
}

fn split_path_line_suffix(p: &str) -> Option<(&str, u32)> {
    // Handle `path:42` or `path:42:10` without tripping on Windows drive letters like `C:/foo`
    let (head, tail) = p.rsplit_once(':')?;
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if head.len() == 1 && head.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    if let Some((head2, line_str)) = head.rsplit_once(':') {
        if !line_str.is_empty()
            && line_str.bytes().all(|b| b.is_ascii_digit())
            && !(head2.len() == 1 && head2.as_bytes()[0].is_ascii_alphabetic())
        {
            return line_str.parse::<u32>().ok().map(|l| (head2, l));
        }
    }
    tail.parse::<u32>().ok().map(|l| (head, l))
}

/// Extract a fenced ```yi-review-json ... ``` (or fallback ```json [...] ```) block and parse findings.
pub fn parse_review_issues(
    text: &str,
    known_files: &[String],
    cwd: Option<&str>,
    id_prefix: &str,
) -> Option<(Vec<ReviewFinding>, String)> {
    if text.trim().is_empty() {
        return None;
    }
    let (block_start, block_end, inner) = find_fenced_review_json(text)?;
    let raw: Value = serde_json::from_str(inner.trim()).ok()?;
    let arr = match &raw {
        Value::Array(a) => a.as_slice(),
        Value::Object(m) => m.get("issues").or_else(|| m.get("findings")).and_then(Value::as_array)?.as_slice(),
        _ => return None,
    };
    let findings = normalize_finding_items(arr, known_files, cwd, id_prefix);
    let mut prose = String::new();
    prose.push_str(&text[..block_start]);
    prose.push_str(&text[block_end..]);
    Some((findings, prose.trim().to_string()))
}

fn find_fenced_review_json(text: &str) -> Option<(usize, usize, &str)> {
    for tag in ["```yi-review-json", "```YI-REVIEW-JSON", "```json", "```JSON"] {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find(tag) {
            let start = search_from + rel;
            let after_tag = start + tag.len();
            let Some(nl_rel) = text[after_tag..].find('\n') else {
                break;
            };
            let header_rest = text[after_tag..after_tag + nl_rel].trim();
            if !header_rest.is_empty() {
                search_from = after_tag;
                continue;
            }
            let body_start = after_tag + nl_rel + 1;
            let Some(close_rel) = text[body_start..].find("```") else {
                break;
            };
            let body_end = body_start + close_rel;
            let block_end = body_end + 3;
            let body = &text[body_start..body_end];
            if tag.eq_ignore_ascii_case("```json") && !body.trim_start().starts_with('[') {
                search_from = block_end;
                continue;
            }
            return Some((start, block_end, body));
        }
    }
    None
}

pub fn normalize_finding_items(
    items: &[Value],
    known_files: &[String],
    cwd: Option<&str>,
    id_prefix: &str,
) -> Vec<ReviewFinding> {
    let mut out = Vec::new();
    for (i, v) in items.iter().enumerate() {
        let Some(obj) = v.as_object() else { continue };
        let sev_raw = obj
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("medium")
            .trim()
            .to_ascii_lowercase();
        let severity = match sev_raw.as_str() {
            "high" | "critical" | "error" => "high",
            "low" | "nit" | "info" => "low",
            _ => "medium",
        }
        .to_string();
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let summary = obj
            .get("summary")
            .or_else(|| obj.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if title.is_empty() && summary.is_empty() {
            continue;
        }
        let raw_file = obj
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut line = obj
            .get("line")
            .and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.trim().parse().ok())))
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0);
        if line.is_none() {
            if let Some(rf) = raw_file.as_deref() {
                if let Some((_, l)) = split_path_line_suffix(rf) {
                    if l > 0 {
                        line = Some(l);
                    }
                }
            }
        }
        let file = raw_file
            .as_deref()
            .and_then(|rf| normalize_review_path(rf, known_files, cwd));
        let suggestion = obj
            .get("suggestion")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let final_title = if title.is_empty() {
            summary.chars().take(60).collect()
        } else {
            title
        };
        out.push(ReviewFinding {
            id: format!("{id_prefix}-{i}"),
            severity,
            title: final_title,
            file,
            raw_file,
            line,
            summary,
            suggestion,
        });
    }
    out
}

fn esc_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unesc_attr(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn read_attr(attrs: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let low_attrs = attrs.to_ascii_lowercase();
    let low_needle = needle.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = low_attrs[from..].find(&low_needle) {
        let pos = from + rel;
        if pos > 0 && !attrs.as_bytes()[pos - 1].is_ascii_whitespace() {
            from = pos + needle.len();
            continue;
        }
        let val_start = pos + needle.len();
        let val_end = attrs[val_start..].find('"')? + val_start;
        return Some(unesc_attr(&attrs[val_start..val_end]));
    }
    None
}

/// Format a `<yi-review-ref ... />` follow-up prompt so Diff cards and ReviewSidePane bind to the finding.
pub fn format_finding_follow_up(
    finding_id: &str,
    file: Option<&str>,
    line: Option<u32>,
    title: Option<&str>,
    question: &str,
) -> String {
    let mut attrs = vec![format!("finding=\"{}\"", esc_attr(finding_id))];
    if let Some(f) = file.map(str::trim).filter(|s| !s.is_empty()) {
        attrs.push(format!("file=\"{}\"", esc_attr(f)));
    }
    if let Some(l) = line.filter(|&l| l > 0) {
        attrs.push(format!("line=\"{l}\""));
    }
    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        attrs.push(format!("title=\"{}\"", esc_attr(t)));
    }
    let body = question.trim();
    if body.is_empty() {
        format!("<yi-review-ref {} />", attrs.join(" "))
    } else {
        format!("<yi-review-ref {} />\n{body}", attrs.join(" "))
    }
}

pub fn parse_finding_follow_up(text: &str) -> Option<(FindingRef, String)> {
    let trimmed = text.trim_start();
    let rest = trimmed
        .strip_prefix("<yi-review-ref")
        .or_else(|| trimmed.strip_prefix("<YI-REVIEW-REF"))?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let close = rest.find("/>")?;
    let attrs = &rest[..close];
    let finding_id = read_attr(attrs, "finding").filter(|s| !s.is_empty())?;
    let file = read_attr(attrs, "file").filter(|s| !s.is_empty());
    let line = read_attr(attrs, "line").and_then(|s| s.parse::<u32>().ok()).filter(|&n| n > 0);
    let title = read_attr(attrs, "title").filter(|s| !s.is_empty());
    let body = rest[close + 2..].trim_start().to_string();
    Some((
        FindingRef {
            finding_id,
            file,
            line,
            title,
        },
        body,
    ))
}

pub fn extract_finding_threads(events: &[Event]) -> HashMap<String, Vec<Value>> {
    let mut threads: HashMap<String, Vec<Value>> = HashMap::new();
    let mut active: Option<FindingRef> = None;
    for ev in events {
        match &ev.body {
            EventBody::UserMessage { text, .. } => {
                if let Some((fref, body)) = parse_finding_follow_up(text) {
                    threads.entry(fref.finding_id.clone()).or_default().push(json!({
                        "seq": ev.seq,
                        "role": "user",
                        "text": body.trim(),
                        "ts": ev.ts,
                        "findingId": fref.finding_id,
                        "file": fref.file,
                        "line": fref.line,
                        "title": fref.title,
                    }));
                    active = Some(fref);
                } else {
                    active = None;
                }
            }
            EventBody::TurnEnd { .. } => {
                active = None;
            }
            EventBody::AssistantText { text, .. } => {
                let Some(ref fref) = active else { continue };
                let clean = text.trim();
                if clean.is_empty() {
                    continue;
                }
                if parse_review_issues(clean, &[], None, "ri").is_some() {
                    active = None;
                    continue;
                }
                threads.entry(fref.finding_id.clone()).or_default().push(json!({
                    "seq": ev.seq,
                    "role": "assistant",
                    "text": clean,
                    "ts": ev.ts,
                    "findingId": fref.finding_id,
                    "file": fref.file,
                    "line": fref.line,
                    "title": fref.title,
                }));
            }
            _ => {}
        }
    }
    threads
}

/// Return the prefix (`"ri"`, `"ri1"`, `"ri2"`, ...) for a 1-based review round.
fn round_id_prefix(round: u32) -> String {
    if round <= 1 {
        "ri".to_string()
    } else {
        format!("ri{}", round - 1)
    }
}

/// Scan a review session's events for parsed `yi-review-json` blocks.
/// Returns `(parsed_rounds, latest_parsed, latest_assistant_text)` where `latest_parsed` is
/// `(round, ev.ts, ev.seq, findings, prose)`.
fn scan_parsed_review_rounds(
    events: &[Event],
    known_files: &[String],
    cwd: Option<&str>,
) -> (u32, Option<(u32, i64, i64, Vec<ReviewFinding>, String)>, String) {
    let mut latest_assistant_text = String::new();
    let mut parsed_structured: Option<(u32, i64, i64, Vec<ReviewFinding>, String)> = None;
    let mut structured_count: u32 = 0;

    for ev in events {
        if let EventBody::AssistantText { text, .. } = &ev.body {
            latest_assistant_text = text.clone();
            let next_round = structured_count + 1;
            let prefix = round_id_prefix(next_round);
            if let Some((issues, prose)) = parse_review_issues(text, known_files, cwd, &prefix) {
                structured_count = next_round;
                parsed_structured = Some((structured_count, ev.ts, ev.seq, issues, prose));
            }
        }
    }
    (structured_count, parsed_structured, latest_assistant_text)
}

/// Latest timestamp of a top-level review prompt (`UserMessage` that is not a `<yi-review-ref>` finding follow-up).
fn latest_review_prompt_ts(events: &[Event]) -> Option<i64> {
    events.iter().rev().find_map(|ev| match &ev.body {
        EventBody::UserMessage { text, .. } if parse_finding_follow_up(text).is_none() => Some(ev.ts),
        _ => None,
    })
}

/// Count `yi-review-json` structured rounds occurring in review turns strictly AFTER `sub_ts`
/// (i.e. only after a new non-follow-up `UserMessage` with `ev.ts > sub_ts` has arrived).
/// Same-turn trailing `yi-review-json` blocks right after `review.submit_findings` are excluded.
fn count_parsed_rounds_after_submission(
    events: &[Event],
    sub_ts: i64,
    known_files: &[String],
    cwd: Option<&str>,
) -> u32 {
    let mut seen_new_prompt = false;
    let mut count = 0u32;
    for ev in events {
        if ev.ts <= sub_ts {
            continue;
        }
        match &ev.body {
            EventBody::UserMessage { text, .. } if parse_finding_follow_up(text).is_none() => {
                seen_new_prompt = true;
            }
            EventBody::AssistantText { text, .. } if seen_new_prompt => {
                if parse_review_issues(text, known_files, cwd, "tmp").is_some() {
                    count = count.saturating_add(1);
                }
            }
            _ => {}
        }
    }
    count
}

/// Build the unified snapshot for a review side chat by merging SQLite-submitted findings,
/// parsed `yi-review-json` assistant blocks, persisted dispositions, and finding follow-up threads.
pub fn get_review_snapshot(hub: &Hub, review_sid: &str) -> Result<ReviewSnapshot> {
    let info = hub.info(review_sid)?;
    if info.review.is_none() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.notReviewSession",
            format!("Session {review_sid} is not a code review side chat"),
        )
        .param("sessionId", review_sid)
        .into());
    }
    let known_files = info
        .review
        .as_ref()
        .map(|m| m.included_files.clone())
        .unwrap_or_default();
    let events = hub.store.events_since(review_sid, 0, 5_000)?;
    let dispositions = hub.store.review_dispositions(review_sid)?;
    let threads = extract_finding_threads(&events);

    let (_parsed_count, parsed_structured, latest_assistant_text) =
        scan_parsed_review_rounds(&events, &known_files, Some(&info.cwd));

    let submitted = hub
        .store
        .latest_review_submitted_findings(review_sid)?
        .and_then(|(round, prose, raw_json, ts)| {
            serde_json::from_str::<Vec<ReviewFinding>>(&raw_json)
                .ok()
                .map(|findings| (round, ts, findings, prose))
        });

    let (round, has_structured, source, snapshot_ts, snapshot_seq, findings, prose) =
        match (submitted, parsed_structured) {
            (Some((sub_round, sub_ts, sub_findings, sub_prose)), Some((par_round, par_ts, par_seq, mut par_findings, par_prose))) => {
                // Count parsed `yi-review-json` blocks strictly in review turns after `sub_ts`.
                // When > 0, `par` belongs to a newer turn than `sub` and its monotonic round is
                // `max(par_round, sub_round + parsed_after_sub)` so multi-round mixed flows never collide IDs.
                let parsed_after_sub =
                    count_parsed_rounds_after_submission(&events, sub_ts, &known_files, Some(&info.cwd));
                if parsed_after_sub > 0 && par_ts > sub_ts {
                    let eff_round = par_round.max(sub_round.saturating_add(parsed_after_sub));
                    if eff_round != par_round {
                        let prefix = round_id_prefix(eff_round);
                        for (idx, item) in par_findings.iter_mut().enumerate() {
                            item.id = format!("{prefix}-{idx}");
                        }
                    }
                    (eff_round, true, "parsed", par_ts, par_seq, par_findings, par_prose)
                } else {
                    (
                        sub_round,
                        true,
                        "submitted",
                        sub_ts,
                        info.last_seq.max(par_seq),
                        sub_findings,
                        sub_prose,
                    )
                }
            }
            (Some((sub_round, sub_ts, sub_findings, sub_prose)), None) => (
                sub_round,
                true,
                "submitted",
                sub_ts,
                info.last_seq,
                sub_findings,
                sub_prose,
            ),
            (None, Some((par_round, par_ts, par_seq, par_findings, par_prose))) => (
                par_round,
                true,
                "parsed",
                par_ts,
                par_seq,
                par_findings,
                par_prose,
            ),
            (None, None) => (
                0,
                false,
                "none",
                info.updated_at,
                info.last_seq,
                vec![],
                latest_assistant_text.trim().to_string(),
            ),
        };

    let agent = info.session_kind_str();
    Ok(ReviewSnapshot {
        session_id: info.id,
        parent_session_id: info.parent_id,
        status: info.status,
        agent,
        tool: info.tool,
        model: info.model,
        round,
        prose,
        has_structured,
        source,
        snapshot_ts,
        snapshot_seq,
        findings,
        dispositions,
        threads,
        meta: info.review,
    })
}

/// Convert a `ReviewSnapshot` into the canonical JSON payload shared by RPC and MCP.
pub fn snapshot_to_json(snap: &ReviewSnapshot) -> Value {
    let mut high = 0u32;
    let mut medium = 0u32;
    let mut low = 0u32;
    let mut open = 0u32;
    let mut adopted = 0u32;
    let mut dismissed = 0u32;

    let findings: Vec<Value> = snap
        .findings
        .iter()
        .map(|f| {
            let disp = snap.dispositions.get(&f.id);
            let status = disp.map(|d| d.status.as_str()).unwrap_or("open");
            match status {
                "adopted" => adopted += 1,
                "dismissed" => dismissed += 1,
                _ => open += 1,
            }
            if status != "dismissed" {
                match f.severity.as_str() {
                    "high" => high += 1,
                    "low" => low += 1,
                    _ => medium += 1,
                }
            }
            let mut v = serde_json::to_value(f).unwrap_or_else(|_| json!({}));
            v["status"] = json!(status);
            if let Some(d) = disp {
                if !d.note.is_empty() {
                    v["note"] = json!(d.note);
                }
                if !d.updated_by.is_empty() {
                    v["updatedBy"] = json!(d.updated_by);
                }
                if d.updated_at > 0 {
                    v["updatedAt"] = json!(d.updated_at);
                }
            }
            if let Some(th) = snap.threads.get(&f.id) {
                if !th.is_empty() {
                    v["threadCount"] = json!(th.len());
                }
            }
            v
        })
        .collect();

    json!({
        "sessionId": snap.session_id,
        "parentSessionId": snap.parent_session_id,
        "status": snap.status,
        "agent": snap.agent,
        "tool": snap.tool.as_str(),
        "model": snap.model,
        "round": snap.round,
        "hasStructured": snap.has_structured,
        "source": snap.source,
        "snapshotTs": snap.snapshot_ts,
        "snapshotSeq": snap.snapshot_seq,
        "prose": snap.prose,
        "review": snap.meta,
        "counts": {
            "total": snap.findings.len(),
            "high": high,
            "medium": medium,
            "low": low,
            "open": open,
            "adopted": adopted,
            "dismissed": dismissed,
        },
        "findings": findings,
        "dispositions": snap.dispositions,
        "threads": snap.threads,
    })
}

/// Submit structured findings from inside a review side chat (`review.submit_findings`).
pub fn submit_findings(
    hub: &Hub,
    review_sid: &str,
    prose: &str,
    raw_findings: &[Value],
) -> Result<Value> {
    let info = hub.info(review_sid)?;
    if info.review.is_none() {
        return Err(AppError::forbidden(
            "review.submitFindingsReviewOnly",
            "Only code review side chats can submit review findings",
        )
        .into());
    }
    let known_files = info
        .review
        .as_ref()
        .map(|m| m.included_files.clone())
        .unwrap_or_default();
    let events = hub.store.events_since(review_sid, 0, 5_000)?;
    let (parsed_rounds, _, _) = scan_parsed_review_rounds(&events, &known_files, Some(&info.cwd));
    let prev_sub = hub.store.latest_review_submitted_findings(review_sid)?;
    let last_prompt_ts = latest_review_prompt_ts(&events);
    let round = match (prev_sub, last_prompt_ts) {
        // Re-submitting within the exact same review turn updates that round in place.
        (Some((sub_round, _, _, sub_ts)), Some(prompt_ts)) if sub_ts >= prompt_ts => sub_round,
        (Some((sub_round, _, _, sub_ts)), _) => {
            let parsed_after_sub =
                count_parsed_rounds_after_submission(&events, sub_ts, &known_files, Some(&info.cwd));
            sub_round
                .saturating_add(parsed_after_sub)
                .max(parsed_rounds)
                .saturating_add(1)
        }
        (None, _) => parsed_rounds.saturating_add(1),
    };
    let prefix = round_id_prefix(round);
    let findings = normalize_finding_items(raw_findings, &known_files, Some(&info.cwd), &prefix);
    let raw_json = serde_json::to_string(&findings)?;
    let now = crate::util::now_ms();
    hub.store
        .save_review_submitted_findings(review_sid, round, prose.trim(), &raw_json, now)?;
    broadcast_review_updated(hub, review_sid, info.parent_id.as_deref());
    Ok(json!({
        "sessionId": review_sid,
        "round": round,
        "count": findings.len(),
        "findings": findings,
    }))
}

/// Persist a disposition change (`open` | `adopted` | `dismissed`) and notify connected clients.
pub fn resolve_finding(
    hub: &Hub,
    review_sid: &str,
    finding_id: &str,
    status: &str,
    note: &str,
    ref_id: Option<&str>,
    updated_by: &str,
) -> Result<Value> {
    let info = hub.info(review_sid)?;
    if info.review.is_none() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.notReviewSession",
            format!("Session {review_sid} is not a code review side chat"),
        )
        .param("sessionId", review_sid)
        .into());
    }
    let st = match status.trim() {
        "open" => "open",
        "adopted" => "adopted",
        "dismissed" => "dismissed",
        other => {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "review.invalidFindingStatus",
                format!("Invalid finding status: {other} (expected open, adopted, or dismissed)"),
            )
            .param("status", other)
            .into());
        }
    };
    let fid = finding_id.trim();
    if fid.is_empty() || fid.len() > 128 {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.invalidFindingId",
            "Invalid finding ID",
        )
        .into());
    }
    let now = crate::util::now_ms();
    hub.store
        .set_review_disposition(review_sid, fid, st, note.trim(), ref_id, updated_by, now)?;
    broadcast_review_updated(hub, review_sid, info.parent_id.as_deref());
    Ok(json!({
        "ok": true,
        "sessionId": review_sid,
        "findingId": fid,
        "status": st,
        "note": note.trim(),
        "updatedBy": updated_by,
        "updatedAt": now,
    }))
}

pub fn broadcast_review_updated(hub: &Hub, review_sid: &str, parent_sid: Option<&str>) {
    hub.publish(
        None,
        methods::EV_REVIEW_UPDATED,
        json!({
            "sessionId": review_sid,
            "parentSessionId": parent_sid,
        }),
    );
}

fn is_review_capable(a: &AgentInfo) -> bool {
    a.capabilities.structured && a.capabilities.mcp
}

fn is_review_eligible(a: &AgentInfo) -> bool {
    a.enabled && a.available && is_review_capable(a)
}

fn supports_structured_perm(a: &AgentInfo, mode: &str) -> bool {
    a.capabilities
        .permission_modes
        .structured
        .iter()
        .any(|m| m == mode)
}

/// Choose a reviewer agent: prefer a different installed structured AI agent than the parent's,
/// falling back to the parent's agent if it is the only available structured agent. When an explicit
/// `permission_mode` is requested and no specific agent was given, prefer agents supporting that mode.
fn pick_reviewer_agent(
    hub: &Hub,
    parent_agent: Option<&AgentId>,
    requested: Option<&ReviewTarget>,
    explicit_perm: Option<&str>,
) -> Result<AgentInfo> {
    let all_agents = crate::server::agents(hub, false);
    pick_reviewer_agent_from(&all_agents, parent_agent, requested, explicit_perm)
}

pub(crate) fn pick_reviewer_agent_from(
    all_agents: &[AgentInfo],
    parent_agent: Option<&AgentId>,
    requested: Option<&ReviewTarget>,
    explicit_perm: Option<&str>,
) -> Result<AgentInfo> {
    let avail_list = || -> String {
        all_agents
            .iter()
            .filter(|a| is_review_eligible(a))
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match requested {
        Some(ReviewTarget::Unsupported(name)) => {
            return Err(AppError::unsupported(
                "review.toolUnsupported",
                format!("Tool {name} does not support structured code review"),
            )
            .param("tool", name.as_str())
            .into());
        }
        Some(ReviewTarget::Agent(req_id)) => {
            let Some(target) = all_agents.iter().find(|a| &a.id == req_id) else {
                if let Some(slug) = req_id.custom_acp_slug() {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "acp.agentNotFound",
                        format!("Custom ACP agent not found: {slug}"),
                    )
                    .param("name", slug)
                    .into());
                }
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.unknownTool",
                    format!("Unknown tool: {}", req_id.as_str()),
                )
                .param("tool", req_id.as_str())
                .param("agent", req_id.as_str())
                .into());
            };
            if target.custom && !target.enabled {
                return Err(AppError::coded(
                    error_codes::UNSUPPORTED,
                    "acp.agentDisabled",
                    format!("Custom ACP agent is disabled: {}", target.display_name),
                )
                .param("name", target.display_name.as_str())
                .into());
            }
            if !is_review_capable(target) {
                return Err(AppError::unsupported(
                    "review.toolUnsupported",
                    format!(
                        "Tool {} does not support structured code review",
                        target.id.as_str()
                    ),
                )
                .param("tool", target.id.as_str())
                .into());
            }
            let any_builtin_eligible = all_agents.iter().any(|a| !a.custom && is_review_eligible(a));
            if (!target.enabled || !target.available) && (target.custom || any_builtin_eligible) {
                let avail = avail_list();
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "review.toolUnavailable",
                    format!(
                        "Tool {} is not installed or unavailable (available: {avail})",
                        target.id.as_str()
                    ),
                )
                .param("tool", target.id.as_str())
                .param("available", avail)
                .into());
            }
            return Ok(target.clone());
        }
        Some(ReviewTarget::AnyCustomAcp) => {
            let custom: Vec<&AgentInfo> = all_agents
                .iter()
                .filter(|a| a.custom && is_review_eligible(a))
                .collect();
            if let Some(mode) = explicit_perm {
                if let Some(a) = custom
                    .iter()
                    .find(|a| Some(&a.id) != parent_agent && supports_structured_perm(a, mode))
                {
                    return Ok((*a).clone());
                }
                if let Some(a) = custom.iter().find(|a| supports_structured_perm(a, mode)) {
                    return Ok((*a).clone());
                }
            }
            if let Some(a) = custom
                .iter()
                .find(|a| Some(&a.id) != parent_agent)
                .or_else(|| custom.first())
            {
                return Ok((*a).clone());
            }
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "review.noAvailableTool",
                "No available AI review tool found on this host",
            )
            .into());
        }
        None => {}
    }

    let eligible: Vec<&AgentInfo> = all_agents
        .iter()
        .filter(|a| !a.custom && is_review_eligible(a))
        .collect();
    let parent_info = parent_agent
        .and_then(|pid| all_agents.iter().find(|a| &a.id == pid))
        .filter(|a| !(a.custom && !a.enabled) && is_review_capable(a));

    if let Some(mode) = explicit_perm {
        if let Some(diff) = eligible
            .iter()
            .find(|a| Some(&a.id) != parent_agent && supports_structured_perm(a, mode))
        {
            return Ok((*diff).clone());
        }
        if let Some(par) = parent_info {
            if (eligible.is_empty() || eligible.iter().any(|a| a.id == par.id))
                && supports_structured_perm(par, mode)
            {
                return Ok(par.clone());
            }
        }
        if let Some(any) = eligible.iter().find(|a| supports_structured_perm(a, mode)) {
            return Ok((*any).clone());
        }
    }
    if let Some(diff) = eligible.iter().find(|a| Some(&a.id) != parent_agent) {
        return Ok((*diff).clone());
    }
    if let Some(par) = parent_info {
        return Ok(par.clone());
    }
    eligible.first().map(|a| (*a).clone()).ok_or_else(|| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "review.noAvailableTool",
            "No available AI review tool found on this host",
        )
        .into()
    })
}

/// Start a cross-tool AI code review side chat under `input.parent_session_id`.
pub fn start_review(hub: &Arc<Hub>, input: StartReviewInput) -> Result<(SessionInfo, ReviewMeta)> {
    let parent = hub.info(&input.parent_session_id)?;
    if parent.side_chat || parent.review.is_some() {
        return Err(AppError::forbidden(
            "review.nestedNotAllowed",
            "Cannot start a nested code review inside a side chat or review session",
        )
        .into());
    }
    if parent.bot.is_some() {
        return Err(AppError::unsupported(
            "review.botUnsupported",
            "Bot sessions do not support starting interactive code review side chats",
        )
        .into());
    }
    let Some(parent_agent_id) = parent.agent_id() else {
        return Err(AppError::unsupported(
            "review.aiSessionOnly",
            "Only AI tool sessions can start code review side chats",
        )
        .into());
    };
    let _review_slot = match hub.console_mcp.spawn_quotas.try_acquire(
        format!("review:{}", parent.id),
        MAX_ACTIVE_REVIEWS_PER_PARENT,
        || {
            hub.list()
                .into_iter()
                .filter(|s| {
                    s.parent_id.as_deref() == Some(parent.id.as_str())
                        && s.review.is_some()
                        && matches!(
                            s.status,
                            SessionStatus::Starting
                                | SessionStatus::Running
                                | SessionStatus::WaitingPermission
                        )
                })
                .count()
        },
    ) {
        Ok(g) => g,
        Err(active_reviews) => {
            return Err(AppError::busy(
                "review.maxActiveReached",
                format!(
                    "This session already has {active_reviews} active code review side chats (limit {MAX_ACTIVE_REVIEWS_PER_PARENT}); wait for one to finish first"
                ),
            )
            .param("active", active_reviews as u64)
            .param("max", MAX_ACTIVE_REVIEWS_PER_PARENT as u64)
            .into());
        }
    };

    let explicit_perm = input
        .permission_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let reviewer = pick_reviewer_agent(
        hub,
        Some(&parent_agent_id),
        input.agent.as_ref(),
        explicit_perm,
    )?;
    let supported_modes: Vec<&str> = reviewer
        .capabilities
        .permission_modes
        .structured
        .iter()
        .map(String::as_str)
        .collect();
    let permission_mode = match explicit_perm {
        Some(mode) => {
            if !supported_modes.contains(&mode) {
                return Err(AppError::unsupported(
                    "perm.modeUnsupported",
                    format!("{} does not support approval mode: {mode}", reviewer.id.as_str()),
                )
                .param("tool", reviewer.id.as_str())
                .param("mode", mode)
                .into());
            }
            mode.to_string()
        }
        None => crate::hub::inherit_permission_mode_from(
            &supported_modes,
            parent.permission_mode.as_deref(),
        ),
    };
    let scope_mode = match input.scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("uncommitted") => "uncommitted",
        Some("branch") => "branch",
        Some("commits") => "commits",
        Some("range") => "range",
        Some(other) => {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "review.unsupportedScope",
                format!(
                    "Unsupported review scope: {other} (expected uncommitted, branch, commits, or range)"
                ),
            )
            .param("scope", other)
            .into());
        }
    };

    let mut scope_req = serde_json::Map::new();
    scope_req.insert("mode".into(), json!(scope_mode));
    scope_req.insert("diff".into(), json!(false));
    if let Some(f) = input.uncommitted_filter.as_deref().filter(|s| !s.is_empty()) {
        scope_req.insert("uncommittedFilter".into(), json!(f));
    }
    if let Some(b) = input.base.as_deref().filter(|s| !s.is_empty()) {
        scope_req.insert("base".into(), json!(b));
    } else if scope_mode == "branch" {
        if let Some(wt_base) = parent.worktree.as_ref().and_then(|w| w.base_branch.as_deref()) {
            scope_req.insert("base".into(), json!(wt_base));
        }
    }
    if let Some(t) = input.target.as_deref().filter(|s| !s.is_empty()) {
        scope_req.insert("target".into(), json!(t));
    }
    if let Some(inc) = input.include_uncommitted {
        scope_req.insert("includeUncommitted".into(), json!(inc));
    }
    if !input.commits.is_empty() {
        scope_req.insert("commits".into(), json!(input.commits));
    }
    if let Some(r) = input.range.as_deref().filter(|s| !s.is_empty()) {
        scope_req.insert("range".into(), json!(r));
    }

    let scope_res = crate::gitops::review_scope(&parent.cwd, &Value::Object(scope_req.clone()))?;
    if let Some(err) = scope_res["error"].as_str().filter(|s| !s.is_empty()) {
        return Err(AppError::i18n(
            "review.scopeResolveFailed",
            format!("Failed to resolve code review scope: {err}"),
        )
        .param("cause", err)
        .into());
    }
    let all_files = scope_res["files"].as_array().cloned().unwrap_or_default();
    let excluded_set: HashSet<String> = input
        .excluded_files
        .iter()
        .map(|s| s.trim().replace('\\', "/"))
        .filter(|s| !s.is_empty())
        .collect();
    let selected_files: Vec<Value> = all_files
        .iter()
        .filter(|f| {
            f["path"]
                .as_str()
                .is_some_and(|p| !excluded_set.contains(p))
        })
        .cloned()
        .collect();
    if selected_files.is_empty() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "review.noChangedFiles",
            "No changed files in the selected review scope",
        )
        .into());
    }

    let selected_paths: Vec<String> = selected_files
        .iter()
        .filter_map(|f| f["path"].as_str().map(str::to_string))
        .collect();
    let total_lines: u64 = selected_files
        .iter()
        .map(|f| f["added"].as_u64().unwrap_or(0) + f["deleted"].as_u64().unwrap_or(0))
        .sum();

    let mut prefed_diff: Option<String> = None;
    let mut prefed_omitted: Vec<String> = Vec::new();
    if selected_files.len() <= PREFED_MAX_FILES && total_lines <= PREFED_MAX_LINES {
        let mut diff_req = scope_req.clone();
        diff_req.insert("diff".into(), json!(true));
        diff_req.insert("paths".into(), json!(selected_paths));
        if let Ok(diff_res) = crate::gitops::review_scope(&parent.cwd, &Value::Object(diff_req)) {
            if diff_res["error"].is_null() {
                let mut combined = String::new();
                let mut omitted = Vec::new();
                for f in diff_res["files"].as_array().into_iter().flatten() {
                    let p = f["path"].as_str().unwrap_or("");
                    if excluded_set.contains(p) {
                        continue;
                    }
                    let d = f["diff"].as_str().unwrap_or("");
                    if d.trim().is_empty() {
                        omitted.push(p.to_string());
                        continue;
                    }
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(&format!("=== [{}] {p} ===\n{d}", f["status"].as_str().unwrap_or("M")));
                    if !d.ends_with('\n') {
                        combined.push('\n');
                    }
                }
                if !combined.is_empty() && combined.chars().count() <= PREFED_MAX_CHARS {
                    prefed_diff = Some(combined);
                    prefed_omitted = omitted;
                }
            }
        }
    }

    let base_used = scope_res["base"]
        .as_str()
        .map(str::to_string)
        .or_else(|| scope_req.get("base").and_then(Value::as_str).map(str::to_string));
    let target_used = scope_res["target"]
        .as_str()
        .map(str::to_string)
        .or_else(|| scope_req.get("target").and_then(Value::as_str).map(str::to_string));
    let scope_label = match scope_mode {
        "uncommitted" => match input.uncommitted_filter.as_deref() {
            Some("staged") => "Staged changes".to_string(),
            Some("tracked") => "Tracked uncommitted".to_string(),
            _ => "Uncommitted changes".to_string(),
        },
        "branch" => format!(
            "{} ← {}",
            base_used.as_deref().unwrap_or("base"),
            target_used.as_deref().unwrap_or("HEAD")
        ),
        "commits" => {
            let n = input.commits.len();
            if n == 1 {
                let short: String = input.commits[0].chars().take(7).collect();
                format!("Commit {short}")
            } else {
                format!("{n} commits")
            }
        }
        "range" => input
            .range
            .clone()
            .or_else(|| scope_res["rangeExpr"].as_str().map(str::to_string))
            .unwrap_or_else(|| "Range".into()),
        _ => scope_mode.to_string(),
    };

    let meta = ReviewMeta {
        scope: scope_mode.to_string(),
        uncommitted_filter: input.uncommitted_filter.clone(),
        base: base_used.clone(),
        target: target_used.clone(),
        include_uncommitted: input.include_uncommitted,
        merge_base: scope_res["mergeBase"].as_str().map(str::to_string),
        base_rev: scope_res["baseRev"].as_str().map(str::to_string),
        end_rev: scope_res["endRev"].as_str().map(str::to_string),
        commits: input.commits.clone(),
        contiguous: scope_res["contiguous"].as_bool(),
        range_expr: scope_res["rangeExpr"]
            .as_str()
            .map(str::to_string)
            .or_else(|| input.range.clone()),
        scope_label: Some(scope_label.clone()),
        included_files: if excluded_set.is_empty() {
            vec![]
        } else {
            selected_paths.clone()
        },
        excluded_files: input.excluded_files.clone(),
        total_files_count: Some(all_files.len() as u32),
    };

    let zh = hub
        .settings
        .read()
        .unwrap()
        .ui_lang
        .as_deref()
        .unwrap_or("zh")
        .starts_with("zh");
    let prompt = build_review_prompt(
        &meta,
        selected_files.len(),
        prefed_diff.as_deref(),
        &prefed_omitted,
        input.focus.as_deref(),
        zh,
    );
    let title = format!("AI Review · {scope_label}");

    let (legacy_tool, legacy_acp) = reviewer.id.to_legacy_pair();
    let info = hub.create(CreateParams {
        agent: Some(reviewer.id.as_str().to_string()),
        tool: legacy_tool.to_string(),
        acp_agent_id: legacy_acp.map(str::to_string),
        mode: Some(SessionMode::Structured),
        cwd: parent.cwd.clone(),
        title: Some(title),
        prompt: Some(prompt),
        model: input.model,
        effort: input.effort,
        permission_mode: Some(permission_mode),
        parent_id: Some(parent.id.clone()),
        side_chat: true,
        inherit_parent_client_mcp: input.inherit_parent_client_mcp,
        account_id: input.account_id,
        review: Some(meta.clone()),
        ai_dispatched: input.ai_dispatched,
        ..Default::default()
    })?;
    broadcast_review_updated(hub, &info.id, Some(&parent.id));
    Ok((info, meta))
}

pub fn build_review_prompt(
    meta: &ReviewMeta,
    files_count: usize,
    prefed_diff: Option<&str>,
    prefed_omitted: &[String],
    focus: Option<&str>,
    zh: bool,
) -> String {
    let mut diff_cmd = "git diff HEAD (and untracked files via git status --short)".to_string();
    let mut scope_desc = "all uncommitted working-tree changes relative to HEAD".to_string();

    match meta.scope.as_str() {
        "uncommitted" => match meta.uncommitted_filter.as_deref() {
            Some("staged") => {
                diff_cmd = "git diff --cached".into();
                scope_desc = "staged uncommitted changes relative to HEAD".into();
            }
            Some("tracked") => {
                diff_cmd = "git diff HEAD".into();
                scope_desc = "tracked uncommitted working-tree changes relative to HEAD (excluding untracked files)".into();
            }
            _ => {}
        },
        "branch" => {
            let pair = match (meta.base.as_deref(), meta.target.as_deref()) {
                (Some(b), Some(t)) => format!("from {b} to {t}"),
                (Some(b), None) => format!("relative to {b}"),
                _ => "on the current branch".to_string(),
            };
            if !meta.include_uncommitted.unwrap_or(false) {
                if let (Some(b), Some(e)) = (meta.base_rev.as_deref(), meta.end_rev.as_deref()) {
                    diff_cmd = format!("git diff {b} {e}");
                }
                scope_desc = format!("committed branch changes {pair} (excluding uncommitted working-tree files)");
            } else {
                if let Some(mb) = meta.merge_base.as_deref().or(meta.base_rev.as_deref()) {
                    diff_cmd = format!("git diff {mb} (and untracked files via git status --short)");
                }
                scope_desc = format!("branch + working-tree changes {pair}");
            }
        }
        "commits" => {
            let short_list: Vec<String> = meta
                .commits
                .iter()
                .map(|h| h.chars().take(7).collect())
                .collect();
            if meta.contiguous == Some(true) {
                if let (Some(b), Some(e)) = (meta.base_rev.as_deref(), meta.end_rev.as_deref()) {
                    diff_cmd = format!("git diff {b} {e}");
                }
                scope_desc = format!("changes introduced by commit(s) {}", short_list.join(", "));
            } else {
                diff_cmd = format!("git show {}", meta.commits.join(" "));
                scope_desc = format!("changes across selected commits ({})", short_list.join(", "));
            }
        }
        "range" => {
            let expr = meta.range_expr.as_deref().unwrap_or("HEAD");
            diff_cmd = match (meta.base_rev.as_deref(), meta.end_rev.as_deref()) {
                (Some(b), Some(e)) => format!("git diff {b} {e}"),
                _ => format!("git diff {expr}"),
            };
            scope_desc = format!("changes in range {expr}");
        }
        _ => {}
    }

    let file_scope_block = if !meta.excluded_files.is_empty() {
        if !meta.included_files.is_empty() && meta.included_files.len() <= 40 {
            let mut lines = vec![format!(
                "IMPORTANT: The user excluded {} file(s). Review ONLY these {} file(s) and ignore all others:",
                meta.excluded_files.len(),
                meta.included_files.len()
            )];
            for p in &meta.included_files {
                lines.push(format!("- {p}"));
            }
            lines.join("\n")
        } else if meta.excluded_files.len() <= 40 {
            let mut lines = vec![format!(
                "IMPORTANT: Skip and DO NOT review these {} excluded file(s):",
                meta.excluded_files.len()
            )];
            for p in &meta.excluded_files {
                lines.push(format!("- {p}"));
            }
            lines.join("\n")
        } else {
            format!(
                "IMPORTANT: {} file(s) were excluded from this review; call `yi_call({{\"action\":\"review.scope\"}})` for the exact included file list.",
                meta.excluded_files.len()
            )
        }
    } else {
        String::new()
    };

    let tool_guidance = if let (Some(_), false) = (prefed_diff, prefed_omitted.is_empty()) {
        let omitted_list = prefed_omitted
            .iter()
            .take(25)
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let extra = if prefed_omitted.len() > 25 {
            format!(" (+{} more)", prefed_omitted.len() - 25)
        } else {
            String::new()
        };
        format!(
            "A partial unified diff for this review is embedded below inside `<yi-review-diff>`. Diff content was omitted for {} selected file(s) (e.g. >200KB, empty, or mode-only): {omitted_list}{extra}. You MUST inspect those omitted files as well, using your native read/search tools, read-only git commands, or `yi_console` `yi_call({{\"action\":\"review.diff\",\"args\":{{\"paths\":[...]}}}})`.",
            prefed_omitted.len()
        )
    } else if prefed_diff.is_some() {
        "The complete unified diff for this review is embedded below inside `<yi-review-diff>`. Start reviewing from it directly without re-running `git diff`. If you need surrounding context, definitions, or callers, use your native read/grep/glob tools or read-only shell commands (`rg`, `git show`, ...).".to_string()
    } else {
        format!(
            "Call `yi_console` `yi_call({{\"action\":\"review.scope\"}})` first for the exact filtered file list. Then inspect changes with `yi_call({{\"action\":\"review.diff\",\"args\":{{...}}}})` or read-only git commands such as `{diff_cmd}`, and use your native read/grep/glob tools for surrounding code."
        )
    };

    let lang_rule = if zh {
        "Write all titles, summaries, and suggestions in concise Chinese."
    } else {
        "Write all titles, summaries, and suggestions in concise English."
    };

    let mut parts = vec![
        format!("You are performing a code review of {scope_desc} ({files_count} changed files)."),
        format!("Do NOT edit, write, delete, or commit any files unless explicitly asked in a follow-up. {tool_guidance}"),
    ];
    if !file_scope_block.is_empty() {
        parts.push(file_scope_block);
    }
    parts.push("Focus on real bugs, logic errors, security/safety issues, race conditions, regressions, and edge cases. Skip trivial style nitpicks unless important.".into());
    parts.push(lang_rule.into());
    if let Some(f) = focus.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("Extra review focus: {f}"));
    }
    if let Some(diff) = prefed_diff {
        parts.push(format!("<yi-review-diff>\n{}\n</yi-review-diff>", diff.trim()));
    }
    parts.push(
        "Optionally call `yi_call({\"action\":\"review.submit_findings\",\"args\":{\"prose\":\"...\",\"findings\":[...]}})` to record structured findings directly, AND always end your reply with a fenced `yi-review-json` block containing an array of findings (or `[]` if no issues found):\n\
```yi-review-json\n\
[\n\
  {\n\
    \"severity\": \"high\" | \"medium\" | \"low\",\n\
    \"title\": \"short issue title\",\n\
    \"file\": \"repo/relative/path.ext\",\n\
    \"line\": 42,\n\
    \"summary\": \"why this is a problem\",\n\
    \"suggestion\": \"concrete fix\"\n\
  }\n\
]\n\
```"
        .into(),
    );
    parts.join("\n\n")
}

enum SettleProbe {
    Settled,
    Pending,
    Missing,
}

fn probe_settled(hub: &Hub, sid: &str, after_seq: i64) -> SettleProbe {
    let Ok(info) = hub.info(sid) else {
        return SettleProbe::Missing;
    };
    let (user_seq, turn_end_seq, error_seq) = hub
        .store
        .turn_settle_seqs(sid, after_seq)
        .unwrap_or((None, None, None));
    let completed_new_turn = match (user_seq, turn_end_seq) {
        (Some(u), Some(te)) => te > u,
        _ => false,
    };
    let has_new_error = error_seq.is_some();
    let drained = info.queued.is_empty() && info.background_tasks.is_empty();
    match info.status {
        SessionStatus::Idle => {
            if drained && completed_new_turn {
                SettleProbe::Settled
            } else if info.queue_paused.as_deref() == Some("error") && has_new_error {
                SettleProbe::Settled
            } else {
                SettleProbe::Pending
            }
        }
        SessionStatus::Exited | SessionStatus::Error => {
            // A terminated/errored process will never auto-drain `rt.queue` on its own (`hub/emit.rs` leaves
            // queued items intact on crash/exit), so settle immediately rather than waiting out the full timeout.
            if info.status == SessionStatus::Error
                || completed_new_turn
                || has_new_error
                || user_seq.is_some()
                || !info.queued.is_empty()
            {
                SettleProbe::Settled
            } else {
                SettleProbe::Pending
            }
        }
        _ => SettleProbe::Pending,
    }
}

/// Wait until a target session completes the turn triggered after `after_seq` (with a `TurnEnd`
/// after the new `UserMessage`, drained queue/background tasks, or terminal `Exited`/`Error` state),
/// up to `timeout_secs`. Returns `false` on timeout or if the target session was deleted.
pub async fn wait_until_settled(
    hub: &Arc<Hub>,
    sid: &str,
    after_seq: i64,
    timeout_secs: u64,
) -> bool {
    let cancel = crate::capabilities::CancelToken::new();
    wait_until_settled_cancellable(hub, sid, after_seq, timeout_secs, &cancel).await
}

/// Cancellable variant of [`wait_until_settled`] wired to per-request MCP `notifications/cancelled`.
/// Returning `false` on cancellation does NOT interrupt or stop the target session.
pub async fn wait_until_settled_cancellable(
    hub: &Arc<Hub>,
    sid: &str,
    after_seq: i64,
    timeout_secs: u64,
    cancel: &crate::capabilities::CancelToken,
) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    let mut rx = hub.bus.subscribe();
    match probe_settled(hub, sid, after_seq) {
        SettleProbe::Settled => return true,
        SettleProbe::Missing => return false,
        SettleProbe::Pending => {}
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.clamp(1, 300));
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let wait_step = (deadline - now).min(Duration::from_millis(500));
        tokio::select! {
            _ = cancel.cancelled() => return false,
            res = tokio::time::timeout(wait_step, rx.recv()) => match res {
                Ok(Ok(ob)) => {
                    let match_sid = ob.session_id.as_deref() == Some(sid)
                        || ob.params["id"].as_str() == Some(sid)
                        || ob.params["sessionId"].as_str() == Some(sid);
                    if match_sid {
                        match probe_settled(hub, sid, after_seq) {
                            SettleProbe::Settled => return true,
                            SettleProbe::Missing => return false,
                            SettleProbe::Pending => {}
                        }
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => {
                    match probe_settled(hub, sid, after_seq) {
                        SettleProbe::Settled => return true,
                        SettleProbe::Missing => return false,
                        SettleProbe::Pending => {}
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yi_review_json_normalizes_paths_and_handles_follow_ups() {
        let text = "Looks mostly solid.\n\n```yi-review-json\n[\n  {\"severity\":\"critical\",\"title\":\"Null deref\",\"file\":\"a/src/app.rs:42\",\"summary\":\"May panic\",\"suggestion\":\"Guard None\"},\n  {\"severity\":\"nit\",\"title\":\"Unused var\",\"file\":\"./src/lib.rs\",\"line\":7,\"summary\":\"Dead variable\"}\n]\n```\n";
        let known = vec!["src/app.rs".to_string(), "src/lib.rs".to_string()];
        let (issues, prose) = parse_review_issues(text, &known, Some("/repo"), "ri").unwrap();
        assert_eq!(prose, "Looks mostly solid.");
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].id, "ri-0");
        assert_eq!(issues[0].severity, "high");
        assert_eq!(issues[0].file.as_deref(), Some("src/app.rs"));
        assert_eq!(issues[0].line, Some(42));
        assert_eq!(issues[1].id, "ri-1");
        assert_eq!(issues[1].severity, "low");
        assert_eq!(issues[1].file.as_deref(), Some("src/lib.rs"));

        let msg = format_finding_follow_up("ri-0", Some("src/app.rs"), Some(42), Some("Null deref"), "Is this reachable?");
        let (fref, body) = parse_finding_follow_up(&msg).unwrap();
        assert_eq!(fref.finding_id, "ri-0");
        assert_eq!(fref.file.as_deref(), Some("src/app.rs"));
        assert_eq!(fref.line, Some(42));
        assert_eq!(body, "Is this reachable?");
    }

    #[test]
    fn build_review_prompt_handles_non_ascii_commit_refs() {
        let meta = ReviewMeta {
            scope: "commits".into(),
            uncommitted_filter: None,
            base: None,
            target: None,
            include_uncommitted: None,
            merge_base: None,
            base_rev: None,
            end_rev: None,
            commits: vec!["tag/résumé-v1".into(), "branche-très-longue".into()],
            contiguous: Some(false),
            range_expr: None,
            scope_label: Some("Commit tag/rés".into()),
            included_files: vec![],
            excluded_files: vec![],
            total_files_count: Some(1),
        };
        let prompt = build_review_prompt(&meta, 1, None, &[], None, true);
        assert!(prompt.contains("tag/rés"), "prompt should safely truncate multi-byte UTF-8 commit refs: {prompt}");
    }

    #[test]
    fn pick_reviewer_agent_respects_explicit_permission_mode_and_open_agents() {
        let mk = |id: &str, modes: &[&str]| -> AgentInfo {
            let mut caps = yi_proto::AgentCapabilities::default();
            caps.structured = true;
            caps.mcp = true;
            caps.permission_modes.structured = modes.iter().map(|s| s.to_string()).collect();
            AgentInfo {
                id: AgentId::try_new(id).unwrap(),
                display_name: id.to_string(),
                custom: false,
                enabled: true,
                available: true,
                path: None,
                version: None,
                color: None,
                login_hint: None,
                oauth_isolation: yi_proto::AccountIsolation::Isolated,
                account_count: 0,
                active_account_id: None,
                active_account_label: None,
                capabilities: caps,
            }
        };
        let a_alpha = mk("alpha", &["default", "acceptEdits", "plan", "auto", "bypass"]);
        let a_beta = mk("beta", &["default", "plan", "bypass"]);
        let a_gamma = mk("gamma", &["default", "plan", "auto", "bypass"]);
        let a_delta = mk("delta", &["default", "acceptEdits", "bypass"]);
        let a_acme = mk("acme-agent", &["default", "plan", "auto"]);

        // Skips beta (no `auto`) and selects another available agent supporting `auto`
        assert_eq!(
            pick_reviewer_agent_from(
                &[a_alpha.clone(), a_beta.clone(), a_gamma.clone()],
                Some(&a_alpha.id),
                None,
                Some("auto"),
            )
            .unwrap()
            .id,
            a_gamma.id
        );
        // Falls back to parent agent when no other installed agent supports `auto`
        assert_eq!(
            pick_reviewer_agent_from(
                &[a_alpha.clone(), a_beta.clone()],
                Some(&a_alpha.id),
                None,
                Some("auto"),
            )
            .unwrap()
            .id,
            a_alpha.id
        );
        // Skips delta (no `plan`) and falls back to gamma parent when it supports `plan`
        assert_eq!(
            pick_reviewer_agent_from(
                &[a_delta.clone(), a_gamma.clone()],
                Some(&a_gamma.id),
                None,
                Some("plan"),
            )
            .unwrap()
            .id,
            a_gamma.id
        );
        // When no installed agent supports the explicit mode, falls back so start_review emits perm.modeUnsupported
        let fallback = pick_reviewer_agent_from(
            &[a_beta.clone(), a_delta.clone()],
            Some(&a_beta.id),
            None,
            Some("auto"),
        )
        .unwrap();
        assert!(!supports_structured_perm(&fallback, "auto"));
        // Explicit requested agent is preserved (validated downstream by start_review)
        assert_eq!(
            pick_reviewer_agent_from(
                &[a_alpha.clone(), a_beta.clone(), a_gamma.clone()],
                Some(&a_alpha.id),
                Some(&ReviewTarget::Agent(a_beta.id.clone())),
                Some("auto"),
            )
            .unwrap()
            .id,
            a_beta.id
        );
        // Open 10th built-in agent (`acme-agent`) works for both auto-pick and explicit targeting
        assert_eq!(
            pick_reviewer_agent_from(
                &[a_alpha.clone(), a_acme.clone()],
                Some(&a_alpha.id),
                None,
                Some("auto"),
            )
            .unwrap()
            .id,
            a_acme.id
        );
        assert_eq!(
            pick_reviewer_agent_from(
                &[a_alpha.clone(), a_acme.clone()],
                Some(&a_alpha.id),
                Some(&ReviewTarget::Agent(a_acme.id.clone())),
                None,
            )
            .unwrap()
            .id,
            a_acme.id
        );
    }

    #[test]
    fn review_snapshot_preserves_custom_acp_agent_id() {
        let snap = ReviewSnapshot {
            session_id: "rev-1".into(),
            parent_session_id: Some("par-1".into()),
            status: SessionStatus::Idle,
            agent: "acp:copilot".into(),
            tool: ToolKind::Acp,
            model: None,
            round: 1,
            prose: String::new(),
            has_structured: false,
            source: "none",
            snapshot_ts: 1,
            snapshot_seq: 0,
            findings: vec![],
            dispositions: HashMap::new(),
            threads: HashMap::new(),
            meta: None,
        };
        let v = snapshot_to_json(&snap);
        assert_eq!(v["agent"], "acp:copilot");
        assert_eq!(v["tool"], "acp");
    }
}
