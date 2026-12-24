//! SQLite persistence: session metadata, event log, usage records, queued messages.

use anyhow::Result;
use yi_proto::{BrowserBookmark, BrowserProfile, Event, EventBody, ExternalMcpTier, HistoryEntry, ModelConfigOption, PendingConsoleConfirm, ReviewFindingDisposition, ScheduleOverlapPolicy, SearchMessageRole, SearchSessionScope, SessionInfo, SessionSchedule, SessionScheduleKind, SessionScheduleRun, SidebarOrder, SlashCommand, Usage, UserMessageSummary};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
#[cfg(test)]
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

const KIND_BACKFILLED_META_KEY: &str = "events.kind_backfilled_v1";
const USER_MSG_SEARCH_BACKFILLED_META_KEY: &str = "user_message_search.backfilled_v1";
const USAGE_WORKTREE_BACKFILLED_META_KEY: &str = "migration_usage_worktree_backfill_v1";
const SIDEBAR_ORDER_META_KEY: &str = "sidebar.order.v1";
const READ_POOL_SIZE: usize = 2;
const MAX_USER_SEARCH_BYTES: usize = 16 * 1024;
const MAX_SEARCH_TOKENS: usize = 8;
const SEARCH_FALLBACK_BATCH_SIZE: usize = 500;

/// Tokenize a search query on whitespace into deduplicated lowercase terms (capped at 8).
pub(crate) fn tokenize_search_query(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in q.split_whitespace() {
        let tok = raw.to_lowercase();
        if tok.is_empty() || out.contains(&tok) {
            continue;
        }
        out.push(tok);
        if out.len() >= MAX_SEARCH_TOKENS {
            break;
        }
    }
    out
}

/// True when SQLite's ASCII-only case-insensitive `LIKE` matches `tok` identically to full Unicode case folding
/// (true for all ASCII text and caseless scripts such as CJK; false for cased non-ASCII letters like `ü`/`é`).
fn token_is_sql_like_safe(tok: &str) -> bool {
    tok.chars().all(|c| {
        c.is_ascii()
            || (c.to_uppercase().eq(std::iter::once(c)) && c.to_lowercase().eq(std::iter::once(c)))
    })
}

fn escape_like_pattern(tok: &str) -> String {
    format!(
        "%{}%",
        tok.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Strip leading `<tag ...>...</tag>` blocks for any tag in `allowed_tags` using exact tag pairing.
fn strip_leading_tagged_blocks<'a>(mut s: &'a str, allowed_tags: &[&str]) -> &'a str {
    loop {
        let trimmed = s.trim_start();
        let Some(after_lt) = trimmed.strip_prefix('<') else {
            return trimmed;
        };
        let mut matched = None;
        for &tag in allowed_tags {
            if let Some(rest) = after_lt.strip_prefix(tag) {
                if rest.starts_with('>') || rest.starts_with(char::is_whitespace) {
                    matched = Some((tag, rest));
                    break;
                }
            }
        }
        let Some((tag, rest)) = matched else {
            return trimmed;
        };
        let mut in_quote = false;
        let mut open_end = None;
        for (idx, b) in rest.bytes().enumerate() {
            if b == b'"' {
                in_quote = !in_quote;
            } else if b == b'>' && !in_quote {
                open_end = Some(idx);
                break;
            }
        }
        let Some(gt_idx) = open_end else {
            return trimmed;
        };
        let after_open = &rest[gt_idx + 1..];
        let close_tag = format!("</{tag}>");
        let Some(close_idx) = after_open.find(&close_tag) else {
            return trimmed;
        };
        s = &after_open[close_idx + close_tag.len()..];
    }
}

fn strip_trailing_session_naming(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_end();
        let Some(without_close) = trimmed.strip_suffix("</yi-session-naming>") else {
            return trimmed;
        };
        let Some(open_idx) = without_close.rfind("<yi-session-naming>") else {
            return trimmed;
        };
        s = &without_close[..open_idx];
    }
}

/// Strip all `<yi-context ...>\n...\n</yi-context>` and `<yi-context-N ...>\n...\n</yi-context-N>`
/// blocks with exact tag-name pairing (mirroring `app/src/contextRefs.ts` without regex backreferences).
fn strip_all_yi_context_blocks(s: &str) -> String {
    if !s.contains("<yi-context") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = s[cursor..].find("<yi-context") {
        let open_start = cursor + rel;
        let after_prefix = open_start + "<yi-context".len();
        let mut tag_end = after_prefix;
        if bytes.get(tag_end) == Some(&b'-') {
            let digit_start = tag_end + 1;
            let mut d = digit_start;
            while bytes.get(d).is_some_and(|b| b.is_ascii_digit()) {
                d += 1;
            }
            if d > digit_start {
                tag_end = d;
            }
        }
        let tag_name = &s[open_start + 1..tag_end];
        let mut parsed_block_end = None;
        if bytes.get(tag_end).is_some_and(|b| *b == b' ' || *b == b'\t') {
            let attr_start = tag_end + 1;
            if let Some(gt_rel) = s[attr_start..].find(['>', '\n', '\r']) {
                let gt_pos = attr_start + gt_rel;
                if bytes[gt_pos] == b'>' && gt_pos > attr_start {
                    let after_gt = gt_pos + 1;
                    let body_start = if s[after_gt..].starts_with("\r\n") {
                        Some(after_gt + 2)
                    } else if s[after_gt..].starts_with('\n') {
                        Some(after_gt + 1)
                    } else {
                        None
                    };
                    if let Some(body_start) = body_start {
                        let close_tag = format!("</{tag_name}>");
                        let mut search_from = body_start;
                        while let Some(close_rel) = s[search_from..].find(&close_tag) {
                            let close_pos = search_from + close_rel;
                            if close_pos > 0 && bytes[close_pos - 1] == b'\n' {
                                parsed_block_end = Some(close_pos + close_tag.len());
                                break;
                            }
                            search_from = close_pos + close_tag.len();
                        }
                    }
                }
            }
        }
        if let Some(block_end) = parsed_block_end {
            out.push_str(&s[cursor..open_start]);
            if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.push('\n');
            }
            cursor = block_end;
        } else {
            out.push_str(&s[cursor..after_prefix]);
            cursor = after_prefix;
        }
    }
    out.push_str(&s[cursor..]);
    out
}

/// Clean a stored `UserMessage` for user-message content indexing and search.
/// Excludes non-human origins (`bot-engine`, `collab`), synthetic `/compact` and auto-continue prompts,
/// leading engine/handoff/naming wrappers, and all `<yi-context>` blocks.
/// Returns `Some((clean_text, clean_text_lower))` when searchable user text remains.
pub(crate) fn clean_user_message_for_search(text: &str, origin: Option<&str>) -> Option<(String, String)> {
    const OWNER_SYNC_TAGS: &[&str] = &[
        "notes",
        "soul-updated",
        "memories",
        "connectors",
        "connectors-updated",
        "sops",
        "sops-updated",
    ];
    const SYSTEM_WRAPPER_TAGS: &[&str] = &[
        "yi-account-handoff",
        "yi-workspace-handoff",
        "yi-side-context",
        "yi-rewind-context",
        "yi-session-naming",
        "yi-collab-notify",
        "yi-schedule",
    ];
    if matches!(origin, Some("bot-engine") | Some("collab") | Some("schedule")) {
        return None;
    }
    let mut s = text;
    if origin == Some("bot-owner") {
        s = strip_leading_tagged_blocks(s, OWNER_SYNC_TAGS);
    }
    s = strip_leading_tagged_blocks(s, SYSTEM_WRAPPER_TAGS);
    s = strip_trailing_session_naming(s);
    let stripped_ctx = strip_all_yi_context_blocks(s);
    let s2 = strip_trailing_session_naming(strip_leading_tagged_blocks(&stripped_ctx, SYSTEM_WRAPPER_TAGS));
    let trimmed = s2.trim();
    if trimmed.is_empty()
        || trimmed == "/compact"
        || crate::hub::is_system_continue_prompt(trimmed)
    {
        return None;
    }
    let capped = truncate_utf8_bytes(trimmed, MAX_USER_SEARCH_BYTES).trim_end();
    if capped.is_empty() {
        return None;
    }
    let clean = capped.to_string();
    let lower = clean.to_lowercase();
    Some((clean, lower))
}

#[derive(serde::Deserialize)]
struct KindOnly<'a> {
    #[serde(borrow, default)]
    kind: Option<std::borrow::Cow<'a, str>>,
}

/// Append a single serialized `Event` JSON object (`{"seq":N,"ts":T,...}`) directly into `out`
/// without `EventBody` deserialization or `RawValue` re-lexing on already-validated single-line rows.
/// Unbackfilled (`kind.is_empty()`), unrecognized (`kind == "unknown"`), `handoff` (needing v1->v2
/// `agent` normalization), and multi-line (`\n`/`\r`) rows round-trip through `EventBody` so
/// malformed rows are safely skipped and pretty-printed JSON never breaks line-delimited RPC framing.
fn append_raw_event_json(out: &mut String, seq: i64, ts: i64, kind: &str, body_json: &str) -> bool {
    let trimmed = body_json.trim();
    let has_newline = trimmed.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r');
    if !kind.is_empty()
        && kind != "unknown"
        && kind != "handoff"
        && !has_newline
        && trimmed.starts_with('{')
        && trimmed.ends_with('}')
    {
        let inner = trimmed[1..trimmed.len() - 1].trim();
        let _ = write!(out, "{{\"seq\":{seq},\"ts\":{ts}");
        if !inner.is_empty() {
            out.push(',');
            out.push_str(inner);
        }
        out.push('}');
        return true;
    }
    let Ok(body) = serde_json::from_str::<EventBody>(body_json) else {
        return false;
    };
    let Ok(json) = serde_json::to_string(&Event { seq, ts, body }) else {
        return false;
    };
    out.push_str(&json);
    true
}

/// Assemble a wire-ready `Event` JSON fragment from SQLite `(seq, ts, kind, body)` without
/// deserializing `EventBody` into Rust structs or `serde_json::Value`.
#[cfg(test)]
fn raw_event_json(seq: i64, ts: i64, kind: &str, body_json: &str) -> Option<Box<RawValue>> {
    let mut s = String::with_capacity(body_json.len() + 36);
    if !append_raw_event_json(&mut s, seq, ts, kind, body_json) {
        return None;
    }
    RawValue::from_string(s).ok()
}

#[derive(Debug, Clone)]
pub struct CachedHistoryRow {
    pub path: String,
    pub mtime_ms: i64,
    pub size: u64,
    pub valid: bool,
    pub id: String,
    pub cwd: String,
    pub title: String,
    pub updated_at: i64,
    pub message_count: Option<u64>,
    pub readable: bool,
}

#[derive(Debug, Clone)]
pub struct UsageRow {
    pub ts: i64,
    pub session_id: String,
    pub tool: String,
    pub cwd: String,
    pub model: String,
    pub external_id: String,
    pub usage: Usage,
}

#[derive(Debug, Clone)]
pub struct IdempotencyRecord {
    pub request_hash: String,
    pub response_json: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCacheSource {
    Probe,
    Session,
}

impl CommandCacheSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Session => "session",
        }
    }
}

pub struct Store {
    conn: Mutex<Connection>,
    /// File-backed read-only connection pool so concurrent reads never block writes or each other.
    /// Empty for in-memory stores (which fall back to `conn`).
    read_pool: Vec<Mutex<Option<Connection>>>,
    read_rr: AtomicUsize,
    /// Set once every row in `events` has its `kind` column populated (avoids `body GLOB` fallback).
    kind_backfilled: AtomicBool,
    /// Set once all legacy `user_message` events have been indexed into `user_message_search`.
    user_msg_search_backfilled: AtomicBool,
}

impl Drop for Store {
    fn drop(&mut self) {
        self.close_readers();
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path)?;
        let read_path = (path != Path::new(":memory:")).then_some(path);
        Self::init(conn, read_path)
    }

    #[cfg(test)]
    pub fn open_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory()?, None)
    }

    /// Explicitly drop all read-only SQLite handles (important on Windows before removing/replacing DB files).
    pub fn close_readers(&self) {
        for slot in &self.read_pool {
            if let Ok(mut g) = slot.lock() {
                let _ = g.take();
            }
        }
    }

    fn open_read_conn(path: &Path) -> Result<Connection> {
        let rc = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        rc.execute_batch(
            "PRAGMA query_only=ON;
             PRAGMA busy_timeout=5000;
             PRAGMA cache_size=-16000;",
        )?;
        // mmap may fail on restricted filesystems/platforms; treat as best-effort.
        let _ = rc.execute_batch("PRAGMA mmap_size=67108864;");
        Ok(rc)
    }

    fn with_read_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        if !self.read_pool.is_empty() {
            let start = self.read_rr.fetch_add(1, Ordering::Relaxed) % self.read_pool.len();
            for offset in 0..self.read_pool.len() {
                let idx = (start + offset) % self.read_pool.len();
                if let Ok(guard) = self.read_pool[idx].try_lock() {
                    if let Some(ref conn) = *guard {
                        return f(conn);
                    }
                }
            }
            let guard = self.read_pool[start].lock().unwrap();
            if let Some(ref conn) = *guard {
                return f(conn);
            }
        }
        let guard = self.conn.lock().unwrap();
        f(&guard)
    }

    /// True if legacy rows in `events` still need their `kind` column populated in the background.
    pub fn needs_kind_backfill(&self) -> bool {
        !self.kind_backfilled.load(Ordering::Acquire)
    }

    /// True if legacy `user_message` rows still need indexing into `user_message_search`.
    pub fn needs_user_search_backfill(&self) -> bool {
        !self.user_msg_search_backfilled.load(Ordering::Acquire)
    }

    /// Backfill up to `batch_size` `user_message` rows from `events` into `user_message_search`.
    /// Uses `WHERE EXISTS (SELECT 1 FROM events ...)` on write so concurrent `/clear`, `rewind`,
    /// or `delete_session` can never be resurrected as zombie index entries.
    pub fn backfill_user_message_search_batch(
        &self,
        cursor: &mut Option<(String, i64)>,
        batch_size: usize,
    ) -> Result<bool> {
        if self.user_msg_search_backfilled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let batch_size = batch_size.max(1);
        let kind_backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let rows: Vec<(String, i64, i64, String)> = self.with_read_conn(|c| {
            if kind_backfilled {
                // Drive from `sessions` via `CROSS JOIN` so SQLite probes the composite
                // `events_session_kind_seq(session_id, kind, seq)` index instead of scanning the
                // full `events` table (dominated by non-text tool/diff payloads).
                if let Some((ref last_sid, last_seq)) = *cursor {
                    let mut st = c.prepare(
                        "SELECT e.session_id, e.seq, e.ts, e.body
                         FROM sessions s
                         CROSS JOIN events e ON e.session_id = s.id
                         WHERE s.id >= ?1
                           AND e.kind = 'user_message'
                           AND (s.id > ?1 OR e.seq > ?2)
                         ORDER BY s.id ASC, e.seq ASC
                         LIMIT ?3",
                    )?;
                    let mapped = st.query_map(params![last_sid, last_seq, batch_size as i64], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })?;
                    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
                } else {
                    let mut st = c.prepare(
                        "SELECT e.session_id, e.seq, e.ts, e.body
                         FROM sessions s
                         CROSS JOIN events e ON e.session_id = s.id
                         WHERE e.kind = 'user_message'
                         ORDER BY s.id ASC, e.seq ASC
                         LIMIT ?1",
                    )?;
                    let mapped = st.query_map(params![batch_size as i64], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    })?;
                    Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
                }
            } else if let Some((ref last_sid, last_seq)) = *cursor {
                let mut st = c.prepare(
                    "SELECT session_id, seq, ts, body FROM events
                     WHERE (session_id, seq) > (?1, ?2)
                       AND (kind = 'user_message' OR (kind = '' AND json_extract(body, '$.kind') = 'user_message'))
                     ORDER BY session_id ASC, seq ASC
                     LIMIT ?3",
                )?;
                let mapped = st.query_map(params![last_sid, last_seq, batch_size as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            } else {
                let mut st = c.prepare(
                    "SELECT session_id, seq, ts, body FROM events
                     WHERE (kind = 'user_message' OR (kind = '' AND json_extract(body, '$.kind') = 'user_message'))
                     ORDER BY session_id ASC, seq ASC
                     LIMIT ?1",
                )?;
                let mapped = st.query_map(params![batch_size as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            }
        })?;

        let fetched = rows.len();
        if let Some((sid, seq, _, _)) = rows.last() {
            *cursor = Some((sid.clone(), *seq));
        }

        if !rows.is_empty() {
            let entries: Vec<(String, i64, i64, String, String)> = rows
                .into_iter()
                .filter_map(|(sid, seq, ts, body)| {
                    let Ok(EventBody::UserMessage { text, origin, .. }) =
                        serde_json::from_str::<EventBody>(&body)
                    else {
                        return None;
                    };
                    let (clean, lower) = clean_user_message_for_search(&text, origin.as_deref())?;
                    Some((sid, seq, ts, clean, lower))
                })
                .collect();

            if !entries.is_empty() {
                let mut c = self.conn.lock().unwrap();
                let tx = c.transaction()?;
                {
                    let mut st = tx.prepare(
                        "INSERT OR REPLACE INTO user_message_search(session_id, seq, ts, text, text_lower)
                         SELECT ?1, ?2, ?3, ?4, ?5
                         WHERE EXISTS (
                             SELECT 1 FROM events
                             WHERE session_id = ?1 AND seq = ?2 AND (kind = 'user_message' OR kind = '')
                         )",
                    )?;
                    for (sid, seq, ts, clean, lower) in &entries {
                        st.execute(params![sid, seq, ts, clean, lower])?;
                    }
                }
                tx.commit()?;
            }
        }

        if fetched < batch_size {
            self.meta_set(USER_MSG_SEARCH_BACKFILLED_META_KEY, "1")?;
            self.user_msg_search_backfilled.store(true, Ordering::Release);
            return Ok(false);
        }
        Ok(true)
    }

    /// Backfill up to `batch_size` rows in `events` whose `kind` is empty.
    /// Reads on the read-only pool, extracts `kind` without holding any SQLite lock, then updates
    /// in a short write transaction. Returns `Ok(true)` if more batches remain, `Ok(false)` when complete.
    pub fn backfill_event_kinds_batch(
        &self,
        cursor: &mut Option<(String, i64)>,
        batch_size: usize,
    ) -> Result<bool> {
        if self.kind_backfilled.load(Ordering::Acquire) {
            return Ok(false);
        }
        let batch_size = batch_size.max(1);
        let started_from_beginning = cursor.is_none();
        let rows: Vec<(String, i64, String)> = self.with_read_conn(|c| {
            if let Some((ref last_sid, last_seq)) = *cursor {
                let mut st = c.prepare(
                    "SELECT session_id, seq, body FROM events
                     WHERE (session_id, seq) > (?1, ?2) AND kind = ''
                     ORDER BY session_id ASC, seq ASC
                     LIMIT ?3",
                )?;
                let mapped = st.query_map(params![last_sid, last_seq, batch_size as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            } else {
                let mut st = c.prepare(
                    "SELECT session_id, seq, body FROM events
                     WHERE kind = ''
                     ORDER BY session_id ASC, seq ASC
                     LIMIT ?1",
                )?;
                let mapped = st.query_map(params![batch_size as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            }
        })?;

        let fetched = rows.len();
        if let Some((sid, seq, _)) = rows.last() {
            *cursor = Some((sid.clone(), *seq));
        }

        if !rows.is_empty() {
            let updates: Vec<(String, i64, String)> = rows
                .into_iter()
                .map(|(sid, seq, body)| {
                    let kind = serde_json::from_str::<KindOnly>(&body)
                        .ok()
                        .and_then(|k| k.kind)
                        .filter(|k| !k.is_empty())
                        .map(|k| k.into_owned())
                        .unwrap_or_else(|| "unknown".to_string());
                    (sid, seq, kind)
                })
                .collect();

            let mut c = self.conn.lock().unwrap();
            let tx = c.transaction()?;
            {
                let mut st = tx.prepare(
                    "UPDATE events SET kind = ?1 WHERE session_id = ?2 AND seq = ?3 AND kind = ''",
                )?;
                for (sid, seq, kind) in &updates {
                    st.execute(params![kind, sid, seq])?;
                }
            }
            tx.commit()?;
        }

        if fetched < batch_size {
            let has_more: bool = self.with_read_conn(|c| {
                let exists: i64 = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE kind = '' LIMIT 1)",
                    [],
                    |r| r.get(0),
                )?;
                Ok(exists != 0)
            })?;
            if has_more && !started_from_beginning {
                *cursor = None;
                return Ok(true);
            }
            if !has_more {
                self.meta_set(KIND_BACKFILLED_META_KEY, "1")?;
                self.kind_backfilled.store(true, Ordering::Release);
            }
            return Ok(false);
        }
        Ok(true)
    }

    fn init(mut conn: Connection, read_path: Option<&Path>) -> Result<Store> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             PRAGMA cache_size=-16000;
             CREATE TABLE IF NOT EXISTS sessions (
                 id TEXT PRIMARY KEY,
                 info TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS events (
                 session_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 ts INTEGER NOT NULL,
                 kind TEXT NOT NULL DEFAULT '',
                 body TEXT NOT NULL,
                 PRIMARY KEY (session_id, seq)
             );
             CREATE TABLE IF NOT EXISTS user_message_search (
                 session_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 ts INTEGER NOT NULL,
                 text TEXT NOT NULL,
                 text_lower TEXT NOT NULL,
                 PRIMARY KEY (session_id, seq)
             );
             CREATE INDEX IF NOT EXISTS idx_user_message_search_ts ON user_message_search(ts DESC, seq DESC);
             CREATE TABLE IF NOT EXISTS usage_log (
                 session_id TEXT NOT NULL,
                 tool TEXT NOT NULL,
                 ts INTEGER NOT NULL,
                 input_tokens INTEGER NOT NULL,
                 output_tokens INTEGER NOT NULL,
                 cache_read_tokens INTEGER NOT NULL,
                 cache_write_tokens INTEGER NOT NULL,
                 cost_usd REAL NOT NULL,
                 credits REAL NOT NULL
             );
             CREATE INDEX IF NOT EXISTS usage_ts ON usage_log(ts);
             CREATE INDEX IF NOT EXISTS idx_usage_log_session ON usage_log(session_id);
             CREATE TABLE IF NOT EXISTS model_configs (
                 model TEXT PRIMARY KEY,
                 options TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS tool_commands_cache (
                 agent TEXT PRIMARY KEY,
                 commands TEXT NOT NULL,
                 source TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS daemon_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS queues (
                 session_id TEXT PRIMARY KEY,
                 items TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS session_read_grants (
                 caller TEXT NOT NULL,
                 target TEXT NOT NULL,
                 granted_at INTEGER NOT NULL,
                 PRIMARY KEY (caller, target)
             );
             CREATE INDEX IF NOT EXISTS session_read_grants_target ON session_read_grants(target);
             CREATE TABLE IF NOT EXISTS browser_profiles (
                 id TEXT PRIMARY KEY,
                 name TEXT NOT NULL,
                 color TEXT NOT NULL,
                 is_default INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS browser_bookmarks (
                 id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 title TEXT NOT NULL,
                 url TEXT NOT NULL,
                 parent_id TEXT,
                 position INTEGER NOT NULL DEFAULT 0,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_browser_bookmarks_parent_pos ON browser_bookmarks(parent_id, position, created_at);
             CREATE TABLE IF NOT EXISTS worktree_history (
                 worktree_cwd TEXT PRIMARY KEY,
                 repo_root TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS history_index (
                 tool TEXT NOT NULL,
                 path TEXT NOT NULL,
                 mtime_ms INTEGER NOT NULL,
                 size INTEGER NOT NULL,
                 valid INTEGER NOT NULL,
                 id TEXT NOT NULL,
                 cwd TEXT NOT NULL,
                 title TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 message_count INTEGER,
                 readable INTEGER NOT NULL,
                 PRIMARY KEY (tool, path)
             );
             CREATE INDEX IF NOT EXISTS history_index_tool_updated ON history_index(tool, updated_at DESC);
             CREATE TABLE IF NOT EXISTS history_acp_cache (
                 tool TEXT NOT NULL,
                 account_key TEXT NOT NULL,
                 fetched_at INTEGER NOT NULL,
                 entries TEXT NOT NULL,
                 PRIMARY KEY (tool, account_key)
             );
             CREATE TABLE IF NOT EXISTS review_dispositions (
                 session_id TEXT NOT NULL,
                 finding_id TEXT NOT NULL,
                 status TEXT NOT NULL,
                 note TEXT NOT NULL DEFAULT '',
                 ref_id TEXT NOT NULL DEFAULT '',
                 updated_by TEXT NOT NULL DEFAULT 'user',
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (session_id, finding_id)
             );
             CREATE TABLE IF NOT EXISTS review_submitted_findings (
                 session_id TEXT NOT NULL,
                 round INTEGER NOT NULL,
                 prose TEXT NOT NULL DEFAULT '',
                 findings_json TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 PRIMARY KEY (session_id, round)
             );
             CREATE TABLE IF NOT EXISTS console_pending_confirms (
                 confirm_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 domain TEXT NOT NULL,
                 action TEXT NOT NULL,
                 summary TEXT NOT NULL,
                 args_json TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 principal_id TEXT NOT NULL DEFAULT '',
                 client_name TEXT NOT NULL DEFAULT '',
                 cwd TEXT NOT NULL DEFAULT '',
                 tier TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS idx_console_pending_confirms_session ON console_pending_confirms(session_id);
             CREATE TABLE IF NOT EXISTS capability_idempotency (
                 principal_id TEXT NOT NULL,
                 action TEXT NOT NULL,
                 idempotency_key TEXT NOT NULL,
                 request_hash TEXT NOT NULL,
                 response_json TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (principal_id, action, idempotency_key)
             );
             CREATE INDEX IF NOT EXISTS idx_capability_idempotency_updated ON capability_idempotency(updated_at);
             CREATE TABLE IF NOT EXISTS external_principal_resources (
                 principal_id TEXT NOT NULL,
                 resource_kind TEXT NOT NULL,
                 resource_id TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 PRIMARY KEY (principal_id, resource_kind, resource_id)
             );
             CREATE INDEX IF NOT EXISTS idx_ext_principal_res_lookup ON external_principal_resources(resource_kind, resource_id);
             CREATE TABLE IF NOT EXISTS collab_runs (
                 id TEXT PRIMARY KEY,
                 principal_id TEXT NOT NULL,
                 parent_session_id TEXT,
                 hub_session_id TEXT,
                 title TEXT NOT NULL,
                 base_cwd TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL,
                 archived_at INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_collab_runs_principal ON collab_runs(principal_id, updated_at DESC);
             CREATE TABLE IF NOT EXISTS collab_tasks (
                 id TEXT PRIMARY KEY,
                 run_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 agent TEXT NOT NULL,
                 model TEXT,
                 effort TEXT,
                 permission_mode TEXT,
                 read_only INTEGER NOT NULL DEFAULT 0,
                 read_scope TEXT NOT NULL DEFAULT 'none',
                 workspace_mode TEXT NOT NULL DEFAULT 'shared',
                 workspace_source TEXT NOT NULL DEFAULT 'head',
                 base_cwd TEXT NOT NULL,
                 worktree_path TEXT,
                 worktree_branch TEXT,
                 base_commit TEXT,
                 snapshot_commit TEXT,
                 notify_parent INTEGER NOT NULL DEFAULT 0,
                 status TEXT NOT NULL,
                 outcome TEXT NOT NULL,
                 latest_attempt_id TEXT,
                 summary TEXT,
                 artifacts_json TEXT NOT NULL DEFAULT '[]',
                 last_error TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_collab_tasks_run ON collab_tasks(run_id, created_at ASC);
             CREATE TABLE IF NOT EXISTS collab_attempts (
                 id TEXT PRIMARY KEY,
                 task_id TEXT NOT NULL,
                 run_id TEXT NOT NULL,
                 attempt_no INTEGER NOT NULL,
                 session_id TEXT NOT NULL,
                 status TEXT NOT NULL,
                 outcome TEXT NOT NULL,
                 report_done INTEGER NOT NULL DEFAULT 0,
                 report_summary TEXT,
                 last_error TEXT,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL,
                 ended_at INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_collab_attempts_task ON collab_attempts(task_id, attempt_no ASC);
             CREATE INDEX IF NOT EXISTS idx_collab_attempts_session ON collab_attempts(session_id);
             CREATE TABLE IF NOT EXISTS collab_questions (
                 id TEXT PRIMARY KEY,
                 run_id TEXT NOT NULL,
                 task_id TEXT NOT NULL,
                 attempt_id TEXT NOT NULL,
                 question TEXT NOT NULL,
                 options_json TEXT NOT NULL DEFAULT '[]',
                 answer TEXT,
                 status TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 answered_at INTEGER
             );
             CREATE INDEX IF NOT EXISTS idx_collab_questions_run ON collab_questions(run_id, status, created_at ASC);
             CREATE TABLE IF NOT EXISTS session_schedules (
                 id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 name TEXT NOT NULL,
                 prompt TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 cron_expr TEXT,
                 overlap_policy TEXT NOT NULL DEFAULT 'skip',
                 enabled INTEGER NOT NULL DEFAULT 1,
                 paused_reason TEXT,
                 max_runs INTEGER,
                 run_count INTEGER NOT NULL DEFAULT 0,
                 consecutive_errors INTEGER NOT NULL DEFAULT 0,
                 expires_at INTEGER,
                 next_run_at INTEGER,
                 last_run_at INTEGER,
                 last_status TEXT,
                 last_error TEXT,
                 created_by TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_session_schedules_session ON session_schedules(session_id, created_at ASC);
             CREATE INDEX IF NOT EXISTS idx_session_schedules_due ON session_schedules(enabled, next_run_at);
             CREATE TABLE IF NOT EXISTS session_schedule_runs (
                 id TEXT PRIMARY KEY,
                 schedule_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 scheduled_at INTEGER NOT NULL,
                 triggered_at INTEGER NOT NULL,
                 status TEXT NOT NULL,
                 reason TEXT,
                 manual INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_session_schedule_runs_sched ON session_schedule_runs(schedule_id, triggered_at DESC);
             CREATE INDEX IF NOT EXISTS idx_session_schedule_runs_session ON session_schedule_runs(session_id);",
        )?;
        let usage_cols: std::collections::HashSet<String> = {
            let mut st = conn.prepare("PRAGMA table_info(usage_log)")?;
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            cols.filter_map(|r| r.ok()).collect()
        };
        for (col, ddl) in [
            ("cwd", "ALTER TABLE usage_log ADD COLUMN cwd TEXT NOT NULL DEFAULT ''"),
            ("model", "ALTER TABLE usage_log ADD COLUMN model TEXT NOT NULL DEFAULT ''"),
            ("external_id", "ALTER TABLE usage_log ADD COLUMN external_id TEXT NOT NULL DEFAULT ''"),
        ] {
            if !usage_cols.contains(col) {
                conn.execute(ddl, [])?;
            }
        }
        let bp_cols: std::collections::HashSet<String> = {
            let mut st = conn.prepare("PRAGMA table_info(browser_profiles)")?;
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            cols.filter_map(|r| r.ok()).collect()
        };
        if !bp_cols.contains("is_default") {
            conn.execute(
                "ALTER TABLE browser_profiles ADD COLUMN is_default INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let collab_task_cols: std::collections::HashSet<String> = {
            let mut st = conn.prepare("PRAGMA table_info(collab_tasks)")?;
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            cols.filter_map(|r| r.ok()).collect()
        };
        for (col, ddl) in [
            ("permission_mode", "ALTER TABLE collab_tasks ADD COLUMN permission_mode TEXT"),
            ("base_commit", "ALTER TABLE collab_tasks ADD COLUMN base_commit TEXT"),
            ("notify_parent", "ALTER TABLE collab_tasks ADD COLUMN notify_parent INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !collab_task_cols.contains(col) {
                conn.execute(ddl, [])?;
            }
        }
        let confirm_cols: std::collections::HashSet<String> = {
            let mut st = conn.prepare("PRAGMA table_info(console_pending_confirms)")?;
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            cols.filter_map(|r| r.ok()).collect()
        };
        for (col, ddl) in [
            ("principal_id", "ALTER TABLE console_pending_confirms ADD COLUMN principal_id TEXT NOT NULL DEFAULT ''"),
            ("client_name", "ALTER TABLE console_pending_confirms ADD COLUMN client_name TEXT NOT NULL DEFAULT ''"),
            ("cwd", "ALTER TABLE console_pending_confirms ADD COLUMN cwd TEXT NOT NULL DEFAULT ''"),
            ("tier", "ALTER TABLE console_pending_confirms ADD COLUMN tier TEXT NOT NULL DEFAULT ''"),
        ] {
            if !confirm_cols.contains(col) {
                conn.execute(ddl, [])?;
            }
        }
        let usage_worktree_backfilled = conn
            .query_row(
                "SELECT value FROM daemon_meta WHERE key = ?1",
                [USAGE_WORKTREE_BACKFILLED_META_KEY],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
            == Some("1");
        if !usage_worktree_backfilled {
            let tx = conn.transaction()?;
            // Backfill empty snapshot fields from still-existing sessions (never overwriting populated snapshots).
            tx.execute(
                "UPDATE usage_log
                 SET
                   cwd = CASE WHEN cwd != '' THEN cwd ELSE COALESCE(
                     (SELECT COALESCE(NULLIF(json_extract(s.info, '$.worktree.repoRoot'), ''), json_extract(s.info, '$.cwd'), '')
                      FROM sessions s WHERE s.id = usage_log.session_id),
                     ''
                   ) END,
                   model = CASE WHEN model != '' THEN model ELSE COALESCE(
                     (SELECT COALESCE(json_extract(s.info, '$.model'), '')
                      FROM sessions s WHERE s.id = usage_log.session_id),
                     ''
                   ) END,
                   external_id = CASE WHEN external_id != '' THEN external_id ELSE COALESCE(
                     (SELECT COALESCE(json_extract(s.info, '$.externalId'), '')
                      FROM sessions s WHERE s.id = usage_log.session_id),
                     ''
                   ) END
                 WHERE (cwd = '' OR model = '' OR external_id = '')
                   AND EXISTS (
                     SELECT 1 FROM sessions s
                     WHERE s.id = usage_log.session_id
                       AND (
                         (usage_log.cwd = '' AND COALESCE(NULLIF(json_extract(s.info, '$.worktree.repoRoot'), ''), json_extract(s.info, '$.cwd'), '') != '')
                         OR (usage_log.model = '' AND COALESCE(json_extract(s.info, '$.model'), '') != '')
                         OR (usage_log.external_id = '' AND COALESCE(json_extract(s.info, '$.externalId'), '') != '')
                       )
                   )",
                [],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO worktree_history(worktree_cwd, repo_root)
                 SELECT json_extract(info, '$.cwd'), json_extract(info, '$.worktree.repoRoot')
                 FROM sessions
                 WHERE json_extract(info, '$.worktree.repoRoot') IS NOT NULL
                   AND json_extract(info, '$.worktree.repoRoot') != ''
                   AND json_extract(info, '$.cwd') IS NOT NULL
                   AND json_extract(info, '$.cwd') != ''",
                [],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO daemon_meta(key, value) VALUES (?1, '1')",
                [USAGE_WORKTREE_BACKFILLED_META_KEY],
            )?;
            tx.commit()?;
        }
        let event_cols: std::collections::HashSet<String> = {
            let mut st = conn.prepare("PRAGMA table_info(events)")?;
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            cols.filter_map(|r| r.ok()).collect()
        };
        if !event_cols.contains("kind") {
            conn.execute("ALTER TABLE events ADD COLUMN kind TEXT NOT NULL DEFAULT ''", [])?;
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS events_session_kind_seq ON events(session_id, kind, seq)",
            [],
        )?;
        let _ = conn.execute_batch("PRAGMA mmap_size=67108864;");
        let already_backfilled = conn
            .query_row(
                "SELECT value FROM daemon_meta WHERE key = ?1",
                [KIND_BACKFILLED_META_KEY],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
            == Some("1");
        let kind_backfilled = if already_backfilled {
            true
        } else {
            let has_missing: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE kind = '' LIMIT 1)",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(1)
                != 0;
            if !has_missing {
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO daemon_meta(key, value) VALUES (?1, '1')",
                    [KIND_BACKFILLED_META_KEY],
                );
                true
            } else {
                false
            }
        };
        let already_user_search_backfilled = conn
            .query_row(
                "SELECT value FROM daemon_meta WHERE key = ?1",
                [USER_MSG_SEARCH_BACKFILLED_META_KEY],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
            == Some("1");
        let user_msg_search_backfilled = if already_user_search_backfilled {
            true
        } else {
            let has_user_events: bool = conn
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM events
                         WHERE kind = 'user_message'
                            OR (kind = '' AND json_extract(body, '$.kind') = 'user_message')
                         LIMIT 1
                     )",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(1)
                != 0;
            if !has_user_events {
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO daemon_meta(key, value) VALUES (?1, '1')",
                    [USER_MSG_SEARCH_BACKFILLED_META_KEY],
                );
                true
            } else {
                false
            }
        };
        let mut read_pool = Vec::new();
        if let Some(path) = read_path {
            for _ in 0..READ_POOL_SIZE {
                if let Ok(rc) = Self::open_read_conn(path) {
                    read_pool.push(Mutex::new(Some(rc)));
                }
            }
        }
        Ok(Store {
            conn: Mutex::new(conn),
            read_pool,
            read_rr: AtomicUsize::new(0),
            kind_backfilled: AtomicBool::new(kind_backfilled),
            user_msg_search_backfilled: AtomicBool::new(user_msg_search_backfilled),
        })
    }

    /// Host-wide Cursor parameter snapshots. An empty list is a cached unsupported model, not a miss.
    pub fn model_config(&self, model: &str) -> Result<Option<Vec<ModelConfigOption>>> {
        let raw: Option<String> = self.with_read_conn(|c| {
            Ok(c.query_row(
                "SELECT options FROM model_configs WHERE model = ?1",
                [model],
                |r| r.get(0),
            )
            .optional()?)
        })?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn save_model_config(&self, model: &str, options: &[ModelConfigOption]) -> Result<()> {
        // Capabilities are host-wide; selected values belong to a session and must never leak through the cache.
        let options = options.iter().cloned().map(|mut o| { o.current_value.clear(); o }).collect::<Vec<_>>();
        let json = serde_json::to_string(&options)?;
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO model_configs(model, options) VALUES (?1, ?2)",
            params![model, json],
        )?;
        Ok(())
    }

    /// Load persisted agent-wide built-in slash commands (used for cold-session `/` menus across restarts/repos).
    pub fn load_tool_commands(&self, agent: &str) -> Result<Vec<SlashCommand>> {
        let raw: Option<String> = self.with_read_conn(|c| {
            Ok(c.query_row(
                "SELECT commands FROM tool_commands_cache WHERE agent = ?1",
                [agent],
                |r| r.get(0),
            )
            .optional()?)
        })?;
        Ok(raw
            .and_then(|s| serde_json::from_str::<Vec<SlashCommand>>(&s).ok())
            .unwrap_or_default())
    }

    /// Persist agent-wide built-in slash commands.
    /// Empty lists never overwrite existing entries, and `Session` fallback never overwrites
    /// authoritative `Probe` results collected in clean `probe_dir()`.
    pub fn save_tool_commands(
        &self,
        agent: &str,
        commands: &[SlashCommand],
        source: CommandCacheSource,
    ) -> Result<bool> {
        let agent = agent.trim();
        if agent.is_empty() || commands.is_empty() {
            return Ok(false);
        }
        let json = serde_json::to_string(commands)?;
        let now = crate::util::now_ms();
        let conn = self.conn.lock().unwrap();
        if source == CommandCacheSource::Session {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT source FROM tool_commands_cache WHERE agent = ?1",
                    [agent],
                    |r| r.get(0),
                )
                .optional()?;
            if existing.as_deref() == Some(CommandCacheSource::Probe.as_str()) {
                return Ok(false);
            }
        }
        conn.execute(
            "INSERT OR REPLACE INTO tool_commands_cache(agent, commands, source, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params![agent, json, source.as_str(), now],
        )?;
        Ok(true)
    }

    /// Delete persisted agent-wide built-in slash commands (e.g. after CLI upgrade or custom ACP change).
    pub fn delete_tool_commands(&self, agent: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "DELETE FROM tool_commands_cache WHERE agent = ?1",
            [agent],
        )?;
        Ok(())
    }

    /// Small daemon-wide metadata key/value entries persisted across restarts.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        self.with_read_conn(|c| {
            Ok(c.query_row("SELECT value FROM daemon_meta WHERE key = ?1", [key], |r| r.get(0))
                .optional()?)
        })
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO daemon_meta(key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn load_sidebar_order(&self) -> Result<SidebarOrder> {
        let Some(raw) = self.meta_get(SIDEBAR_ORDER_META_KEY)? else {
            return Ok(SidebarOrder::default());
        };
        match serde_json::from_str::<SidebarOrder>(&raw) {
            Ok(order) => Ok(order),
            Err(err) => {
                crate::warn!("ignoring malformed sidebar order in daemon_meta: {err}");
                Ok(SidebarOrder::default())
            }
        }
    }

    pub fn save_sidebar_order(&self, order: &SidebarOrder) -> Result<()> {
        let json = serde_json::to_string(order)?;
        self.meta_set(SIDEBAR_ORDER_META_KEY, &json)
    }

    /// Find user messages and assistant replies containing all whitespace-separated query terms
    /// (case-insensitive), newest first.
    pub fn search(&self, q: &str, limit: usize) -> Result<Vec<(String, i64, i64, EventBody)>> {
        self.search_messages(q, SearchMessageRole::All, limit)
    }

    /// Find messages matching all whitespace-separated query terms (Unicode case-insensitive),
    /// newest first. Both user and assistant legs share the same top-level session filter
    /// (`parentId` empty/null) so `All == User ∪ Assistant`.
    pub fn search_messages(
        &self,
        q: &str,
        role: SearchMessageRole,
        limit: usize,
    ) -> Result<Vec<(String, i64, i64, EventBody)>> {
        if limit == 0 {
            return Ok(vec![]);
        }
        let tokens = tokenize_search_query(q);
        if tokens.is_empty() {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        if matches!(role, SearchMessageRole::User | SearchMessageRole::All) {
            out.extend(self.search_user_messages_leg(&tokens, limit)?);
        }
        if matches!(role, SearchMessageRole::Assistant | SearchMessageRole::All) {
            out.extend(self.search_assistant_messages_leg(&tokens, limit)?);
        }
        if role == SearchMessageRole::All {
            out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
            out.truncate(limit);
        }
        Ok(out)
    }

    fn search_user_messages_leg(
        &self,
        tokens: &[String],
        limit: usize,
    ) -> Result<Vec<(String, i64, i64, EventBody)>> {
        if self.user_msg_search_backfilled.load(Ordering::Acquire) {
            let rows: Vec<(String, i64, i64, String)> = self.with_read_conn(|c| {
                let mut sql = String::from(
                    "SELECT u.session_id, u.seq, u.ts, u.text
                     FROM user_message_search u
                     JOIN sessions s ON s.id = u.session_id
                     WHERE (json_extract(s.info, '$.parentId') IS NULL OR json_extract(s.info, '$.parentId') = '')",
                );
                let mut param_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(tokens.len() + 1);
                for (i, tok) in tokens.iter().enumerate() {
                    let _ = write!(sql, " AND INSTR(u.text_lower, ?{}) > 0", i + 1);
                    param_vals.push(rusqlite::types::Value::Text(tok.clone()));
                }
                let limit_idx = tokens.len() + 1;
                let _ = write!(sql, " ORDER BY u.ts DESC, u.seq DESC LIMIT ?{limit_idx}");
                param_vals.push(rusqlite::types::Value::Integer(limit as i64));
                let mut st = c.prepare(&sql)?;
                let mapped = st.query_map(rusqlite::params_from_iter(param_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            })?;
            return Ok(rows
                .into_iter()
                .map(|(sid, seq, ts, text)| {
                    (
                        sid,
                        seq,
                        ts,
                        EventBody::UserMessage {
                            text,
                            images: vec![],
                            origin: None,
                        },
                    )
                })
                .collect());
        }

        // Transitional fallback while legacy `user_message_search` background backfill is running.
        self.search_user_messages_leg_fallback(tokens, limit, SEARCH_FALLBACK_BATCH_SIZE)
    }

    fn search_user_messages_leg_fallback(
        &self,
        tokens: &[String],
        limit: usize,
        max_batch_size: usize,
    ) -> Result<Vec<(String, i64, i64, EventBody)>> {
        let kind_backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let safe_pats: Vec<String> = tokens
            .iter()
            .filter(|t| token_is_sql_like_safe(t))
            .map(|t| escape_like_pattern(t))
            .collect();
        let has_unsafe = safe_pats.len() < tokens.len();
        let max_batch = max_batch_size.max(1);
        let batch_size = if has_unsafe {
            max_batch
        } else {
            limit.saturating_mul(2).clamp(1, max_batch)
        };

        let mut out = Vec::new();
        let mut cursor: Option<(i64, i64, String)> = None;
        loop {
            let batch: Vec<(String, i64, i64, String)> = self.with_read_conn(|c| {
                let (from_clause, kind_clause) = if kind_backfilled {
                    (
                        "FROM sessions s CROSS JOIN events e ON e.session_id = s.id",
                        "e.kind = 'user_message'",
                    )
                } else {
                    (
                        "FROM events e JOIN sessions s ON s.id = e.session_id",
                        "(e.kind = 'user_message' OR (e.kind = '' AND json_extract(e.body, '$.kind') = 'user_message'))",
                    )
                };
                let mut sql = format!(
                    "SELECT e.session_id, e.seq, e.ts, e.body
                     {from_clause}
                     WHERE (json_extract(s.info, '$.parentId') IS NULL OR json_extract(s.info, '$.parentId') = '')
                       AND {kind_clause}"
                );
                let mut param_vals: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(safe_pats.len() + 4);
                for pat in &safe_pats {
                    let idx = param_vals.len() + 1;
                    let _ = write!(
                        sql,
                        " AND json_extract(e.body, '$.text') LIKE ?{idx} ESCAPE '\\'"
                    );
                    param_vals.push(rusqlite::types::Value::Text(pat.clone()));
                }
                if let Some((cur_ts, cur_seq, ref cur_sid)) = cursor {
                    let p_ts = param_vals.len() + 1;
                    let p_seq = param_vals.len() + 2;
                    let p_sid = param_vals.len() + 3;
                    let _ = write!(
                        sql,
                        " AND (e.ts, e.seq, e.session_id) < (?{p_ts}, ?{p_seq}, ?{p_sid})"
                    );
                    param_vals.push(rusqlite::types::Value::Integer(cur_ts));
                    param_vals.push(rusqlite::types::Value::Integer(cur_seq));
                    param_vals.push(rusqlite::types::Value::Text(cur_sid.clone()));
                }
                let lim_idx = param_vals.len() + 1;
                let _ = write!(
                    sql,
                    " ORDER BY e.ts DESC, e.seq DESC, e.session_id DESC LIMIT ?{lim_idx}"
                );
                param_vals.push(rusqlite::types::Value::Integer(batch_size as i64));
                let mut st = c.prepare(&sql)?;
                let mapped = st.query_map(rusqlite::params_from_iter(param_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            })?;

            let fetched = batch.len();
            if let Some((sid, seq, ts, _)) = batch.last() {
                cursor = Some((*ts, *seq, sid.clone()));
            }
            for (sid, seq, ts, body) in batch {
                let Ok(EventBody::UserMessage { text, origin, .. }) =
                    serde_json::from_str::<EventBody>(&body)
                else {
                    continue;
                };
                let Some((clean, lower)) = clean_user_message_for_search(&text, origin.as_deref())
                else {
                    continue;
                };
                if !tokens.iter().all(|tok| lower.contains(tok)) {
                    continue;
                }
                out.push((
                    sid,
                    seq,
                    ts,
                    EventBody::UserMessage {
                        text: clean,
                        images: vec![],
                        origin: None,
                    },
                ));
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            if fetched < batch_size {
                break;
            }
        }
        Ok(out)
    }

    fn search_assistant_messages_leg(
        &self,
        tokens: &[String],
        limit: usize,
    ) -> Result<Vec<(String, i64, i64, EventBody)>> {
        self.search_assistant_messages_leg_batched(tokens, limit, SEARCH_FALLBACK_BATCH_SIZE)
    }

    fn search_assistant_messages_leg_batched(
        &self,
        tokens: &[String],
        limit: usize,
        max_batch_size: usize,
    ) -> Result<Vec<(String, i64, i64, EventBody)>> {
        let kind_backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let safe_pats: Vec<String> = tokens
            .iter()
            .filter(|t| token_is_sql_like_safe(t))
            .map(|t| escape_like_pattern(t))
            .collect();
        let has_unsafe = safe_pats.len() < tokens.len();
        let max_batch = max_batch_size.max(1);
        // Fetch bounded batches ordered by `(e.ts, e.seq, e.session_id) DESC` and release the
        // read connection between pages so non-ASCII Unicode queries never load the entire
        // `events` table into memory or pin the read pool.
        let batch_size = if has_unsafe {
            max_batch
        } else {
            limit.saturating_mul(2).clamp(1, max_batch)
        };

        let mut out = Vec::new();
        let mut cursor: Option<(i64, i64, String)> = None;
        loop {
            let batch: Vec<(String, i64, i64, String)> = self.with_read_conn(|c| {
                let (from_clause, kind_clause) = if kind_backfilled {
                    (
                        "FROM sessions s CROSS JOIN events e ON e.session_id = s.id",
                        "e.kind = 'assistant_text'",
                    )
                } else {
                    (
                        "FROM events e JOIN sessions s ON s.id = e.session_id",
                        "(e.kind = 'assistant_text' OR (e.kind = '' AND json_extract(e.body, '$.kind') = 'assistant_text'))",
                    )
                };
                let mut sql = format!(
                    "SELECT e.session_id, e.seq, e.ts, e.body
                     {from_clause}
                     WHERE (json_extract(s.info, '$.parentId') IS NULL OR json_extract(s.info, '$.parentId') = '')
                       AND {kind_clause}"
                );
                let mut param_vals: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(safe_pats.len() + 4);
                for pat in &safe_pats {
                    let idx = param_vals.len() + 1;
                    let _ = write!(
                        sql,
                        " AND json_extract(e.body, '$.text') LIKE ?{idx} ESCAPE '\\'"
                    );
                    param_vals.push(rusqlite::types::Value::Text(pat.clone()));
                }
                if let Some((cur_ts, cur_seq, ref cur_sid)) = cursor {
                    let p_ts = param_vals.len() + 1;
                    let p_seq = param_vals.len() + 2;
                    let p_sid = param_vals.len() + 3;
                    let _ = write!(
                        sql,
                        " AND (e.ts, e.seq, e.session_id) < (?{p_ts}, ?{p_seq}, ?{p_sid})"
                    );
                    param_vals.push(rusqlite::types::Value::Integer(cur_ts));
                    param_vals.push(rusqlite::types::Value::Integer(cur_seq));
                    param_vals.push(rusqlite::types::Value::Text(cur_sid.clone()));
                }
                let lim_idx = param_vals.len() + 1;
                let _ = write!(
                    sql,
                    " ORDER BY e.ts DESC, e.seq DESC, e.session_id DESC LIMIT ?{lim_idx}"
                );
                param_vals.push(rusqlite::types::Value::Integer(batch_size as i64));
                let mut st = c.prepare(&sql)?;
                let mapped = st.query_map(rusqlite::params_from_iter(param_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                Ok(mapped.collect::<rusqlite::Result<Vec<_>>>()?)
            })?;

            let fetched = batch.len();
            if let Some((sid, seq, ts, _)) = batch.last() {
                cursor = Some((*ts, *seq, sid.clone()));
            }
            for (sid, seq, ts, body) in batch {
                let Ok(b) = serde_json::from_str::<EventBody>(&body) else {
                    continue;
                };
                let EventBody::AssistantText { ref text, .. } = b else {
                    continue;
                };
                let lower = text.to_lowercase();
                if !tokens.iter().all(|tok| lower.contains(tok)) {
                    continue;
                }
                out.push((sid, seq, ts, b));
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            if fetched < batch_size {
                break;
            }
        }
        Ok(out)
    }

    /// Search distinct sessions whose cleaned user messages match all whitespace-separated query terms
    /// within a single user message (Unicode case-insensitive), returning the latest matching message
    /// `(session_id, seq, ts, clean_text, match_count)` per session sorted by `(ts DESC, seq DESC)`.
    pub fn search_user_message_sessions(
        &self,
        q: &str,
        scope: SearchSessionScope,
        limit: usize,
    ) -> Result<Vec<(String, i64, i64, String, u32)>> {
        if limit == 0 {
            return Ok(vec![]);
        }
        let tokens = tokenize_search_query(q);
        if tokens.is_empty() {
            return Ok(vec![]);
        }
        let scope_sql = match scope {
            SearchSessionScope::Host => {
                "(json_extract(s.info, '$.parentId') IS NULL OR json_extract(s.info, '$.parentId') = '')
                 AND (json_extract(s.info, '$.workspaceDir') IS NULL OR json_extract(s.info, '$.workspaceDir') = '')
                 AND json_extract(s.info, '$.bot') IS NULL
                 AND COALESCE(json_extract(s.info, '$.sideChat'), 0) = 0"
            }
            SearchSessionScope::All => {
                "(json_extract(s.info, '$.parentId') IS NULL OR json_extract(s.info, '$.parentId') = '')
                 AND (json_extract(s.info, '$.workspaceDir') IS NULL OR json_extract(s.info, '$.workspaceDir') = '')
                 AND COALESCE(json_extract(s.info, '$.sideChat'), 0) = 0
                 AND COALESCE(json_extract(s.info, '$.bot.role'), '') != 'task'"
            }
        };

        if self.user_msg_search_backfilled.load(Ordering::Acquire) {
            return self.with_read_conn(|c| {
                let mut sql = format!(
                    "WITH matched AS (
                         SELECT
                             u.session_id,
                             u.seq,
                             u.ts,
                             u.text,
                             ROW_NUMBER() OVER (PARTITION BY u.session_id ORDER BY u.ts DESC, u.seq DESC) AS rn,
                             COUNT(*) OVER (PARTITION BY u.session_id) AS match_count
                         FROM user_message_search u
                         JOIN sessions s ON s.id = u.session_id
                         WHERE {scope_sql}"
                );
                let mut param_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(tokens.len() + 1);
                for (i, tok) in tokens.iter().enumerate() {
                    let _ = write!(sql, " AND INSTR(u.text_lower, ?{}) > 0", i + 1);
                    param_vals.push(rusqlite::types::Value::Text(tok.clone()));
                }
                let limit_idx = tokens.len() + 1;
                let _ = write!(
                    sql,
                    " )
                     SELECT session_id, seq, ts, text, match_count
                     FROM matched
                     WHERE rn = 1
                     ORDER BY ts DESC, seq DESC
                     LIMIT ?{limit_idx}"
                );
                param_vals.push(rusqlite::types::Value::Integer(limit as i64));
                let mut st = c.prepare(&sql)?;
                let rows = st.query_map(rusqlite::params_from_iter(param_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?.max(1) as u32,
                    ))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            });
        }

        // Transitional fallback while legacy `user_message_search` background backfill is running.
        self.search_user_message_sessions_fallback(
            &tokens,
            scope_sql,
            limit,
            SEARCH_FALLBACK_BATCH_SIZE,
        )
    }

    fn search_user_message_sessions_fallback(
        &self,
        tokens: &[String],
        scope_sql: &str,
        limit: usize,
        batch_size: usize,
    ) -> Result<Vec<(String, i64, i64, String, u32)>> {
        let kind_backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let safe_pats: Vec<String> = tokens
            .iter()
            .filter(|t| token_is_sql_like_safe(t))
            .map(|t| escape_like_pattern(t))
            .collect();
        let batch_size = batch_size.max(1);

        // Stream in bounded `(session_id, seq)` batches so we never buffer the entire `events`
        // table in memory; only the compact per-session aggregate (`by_session`) is retained.
        let mut by_session: HashMap<String, (i64, i64, String, u32)> = HashMap::new();
        let mut cursor: Option<(String, i64)> = None;
        loop {
            let batch: Vec<(String, i64, i64, String)> = self.with_read_conn(|c| {
                let mut param_vals: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(safe_pats.len() + 3);
                let mut sql = if kind_backfilled {
                    format!(
                        "SELECT e.session_id, e.seq, e.ts, e.body
                         FROM sessions s
                         CROSS JOIN events e ON e.session_id = s.id
                         WHERE {scope_sql}
                           AND e.kind = 'user_message'"
                    )
                } else {
                    format!(
                        "SELECT e.session_id, e.seq, e.ts, e.body
                         FROM events e
                         JOIN sessions s ON s.id = e.session_id
                         WHERE {scope_sql}
                           AND (e.kind = 'user_message' OR (e.kind = '' AND json_extract(e.body, '$.kind') = 'user_message'))"
                    )
                };
                if let Some((ref cur_sid, cur_seq)) = cursor {
                    let p_sid = param_vals.len() + 1;
                    let p_seq = param_vals.len() + 2;
                    if kind_backfilled {
                        let _ = write!(
                            sql,
                            " AND s.id >= ?{p_sid} AND (s.id > ?{p_sid} OR e.seq > ?{p_seq})"
                        );
                    } else {
                        let _ = write!(sql, " AND (e.session_id, e.seq) > (?{p_sid}, ?{p_seq})");
                    }
                    param_vals.push(rusqlite::types::Value::Text(cur_sid.clone()));
                    param_vals.push(rusqlite::types::Value::Integer(cur_seq));
                }
                for pat in &safe_pats {
                    let idx = param_vals.len() + 1;
                    let _ = write!(
                        sql,
                        " AND json_extract(e.body, '$.text') LIKE ?{idx} ESCAPE '\\'"
                    );
                    param_vals.push(rusqlite::types::Value::Text(pat.clone()));
                }
                let lim_idx = param_vals.len() + 1;
                if kind_backfilled {
                    let _ = write!(sql, " ORDER BY s.id ASC, e.seq ASC LIMIT ?{lim_idx}");
                } else {
                    let _ = write!(
                        sql,
                        " ORDER BY e.session_id ASC, e.seq ASC LIMIT ?{lim_idx}"
                    );
                }
                param_vals.push(rusqlite::types::Value::Integer(batch_size as i64));
                let mut st = c.prepare(&sql)?;
                let rows = st.query_map(rusqlite::params_from_iter(param_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })?;

            let fetched = batch.len();
            if let Some((sid, seq, _, _)) = batch.last() {
                cursor = Some((sid.clone(), *seq));
            }
            for (sid, seq, ts, body) in batch {
                let Ok(EventBody::UserMessage { text, origin, .. }) =
                    serde_json::from_str::<EventBody>(&body)
                else {
                    continue;
                };
                let Some((clean, lower)) = clean_user_message_for_search(&text, origin.as_deref())
                else {
                    continue;
                };
                if !tokens.iter().all(|tok| lower.contains(tok)) {
                    continue;
                }
                by_session
                    .entry(sid)
                    .and_modify(|entry| {
                        entry.3 = entry.3.saturating_add(1);
                        if (ts, seq) > (entry.1, entry.0) {
                            entry.0 = seq;
                            entry.1 = ts;
                            entry.2 = clean.clone();
                        }
                    })
                    .or_insert((seq, ts, clean, 1));
            }
            if fetched < batch_size {
                break;
            }
        }
        let mut out: Vec<(String, i64, i64, String, u32)> = by_session
            .into_iter()
            .map(|(sid, (seq, ts, text, count))| (sid, seq, ts, text, count))
            .collect();
        out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        out.truncate(limit);
        Ok(out)
    }

    /// Find user messages and assistant replies containing `q` (case-insensitive) restricted to `session_ids`,
    /// newest first. Unlike [`Store::search`], this includes child/side/review sessions and filters by allowed
    /// sessions in SQL before `LIMIT` so unrelated host/Bot sessions cannot crowd out results.
    pub fn search_in_sessions(
        &self,
        session_ids: &[String],
        q: &str,
        limit: usize,
    ) -> Result<Vec<(String, i64, i64, EventBody)>> {
        if limit == 0 || session_ids.is_empty() {
            return Ok(vec![]);
        }
        let pat = format!(
            "%{}%",
            q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
        );
        let sql_limit = limit.saturating_mul(2).max(limit.saturating_add(16)) as i64;
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let raw_rows: Vec<(String, i64, i64, String)> = self.with_read_conn(|c| {
            let mut collected = Vec::new();
            // Chunk IN-list below SQLite's variable limit (999) if a host ever has hundreds of granted sessions.
            const CHUNK: usize = 400;
            let kind_clause = if backfilled {
                "e.kind IN ('user_message', 'assistant_text')"
            } else {
                "(e.kind IN ('user_message', 'assistant_text') OR (e.kind = '' AND json_extract(e.body, '$.kind') IN ('user_message', 'assistant_text')))"
            };
            for chunk in session_ids.chunks(CHUNK) {
                let placeholders = (0..chunk.len())
                    .map(|i| format!("?{}", i + 3))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT e.session_id, e.seq, e.ts, e.body
                     FROM events e
                     WHERE e.session_id IN ({placeholders})
                       AND {kind_clause}
                       AND json_extract(e.body, '$.text') LIKE ?1 ESCAPE '\\'
                     ORDER BY e.ts DESC LIMIT ?2"
                );
                let mut st = c.prepare(&sql)?;
                let mut param_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 2);
                param_vals.push(rusqlite::types::Value::Text(pat.clone()));
                param_vals.push(rusqlite::types::Value::Integer(sql_limit));
                for sid in chunk {
                    param_vals.push(rusqlite::types::Value::Text(sid.clone()));
                }
                let rows = st.query_map(rusqlite::params_from_iter(param_vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                for r in rows {
                    collected.push(r?);
                }
            }
            Ok(collected)
        })?;
        let ql = q.to_lowercase();
        let mut out = vec![];
        for (sid, seq, ts, body) in raw_rows {
            let Ok(b) = serde_json::from_str::<EventBody>(&body) else {
                continue;
            };
            let text = match &b {
                EventBody::UserMessage { text, .. } | EventBody::AssistantText { text, .. } => text,
                _ => continue,
            };
            if !text.to_lowercase().contains(&ql) {
                continue;
            }
            out.push((sid, seq, ts, b));
        }
        out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        out.truncate(limit);
        Ok(out)
    }

    pub fn save_session(&self, info: &SessionInfo) -> Result<()> {
        let info_json = serde_json::to_string(info)?;
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO sessions(id, info) VALUES(?1, ?2)
             ON CONFLICT(id) DO UPDATE SET info = excluded.info",
            params![info.id, info_json],
        )?;
        if let Some(wt) = info.worktree.as_ref().filter(|w| !w.repo_root.is_empty()) {
            if !info.cwd.is_empty() {
                c.execute(
                    "INSERT OR REPLACE INTO worktree_history(worktree_cwd, repo_root) VALUES(?1, ?2)",
                    params![info.cwd, wt.repo_root],
                )?;
            }
        }
        Ok(())
    }

    pub fn load_sessions(&self) -> Result<Vec<SessionInfo>> {
        let raw_rows: Vec<String> = self.with_read_conn(|c| {
            let mut st = c.prepare("SELECT info FROM sessions")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for raw in raw_rows {
            if let Ok(info) = serde_json::from_str::<SessionInfo>(&raw) {
                out.push(info);
            }
        }
        Ok(out)
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        tx.execute("DELETE FROM events WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM user_message_search WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM queues WHERE session_id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM session_read_grants WHERE caller = ?1 OR target = ?1",
            params![id],
        )?;
        tx.execute("DELETE FROM review_dispositions WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM review_submitted_findings WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM console_pending_confirms WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM session_schedule_runs WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM session_schedules WHERE session_id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM external_principal_resources WHERE resource_kind = 'session' AND resource_id = ?1",
            params![id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_browser_profiles(&self) -> Result<Vec<BrowserProfile>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT id, name, color, is_default, created_at, updated_at FROM browser_profiles ORDER BY is_default DESC, updated_at DESC, created_at DESC",
            )?;
            let rows = st.query_map([], |r| {
                Ok(BrowserProfile {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    color: r.get(2)?,
                    is_default: r.get::<_, i64>(3).unwrap_or(0) != 0,
                    created_at: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    pub fn get_browser_profile(&self, id: &str) -> Result<Option<BrowserProfile>> {
        self.with_read_conn(|c| {
            let row = c
                .query_row(
                    "SELECT id, name, color, is_default, created_at, updated_at FROM browser_profiles WHERE id = ?1",
                    params![id],
                    |r| {
                        Ok(BrowserProfile {
                            id: r.get(0)?,
                            name: r.get(1)?,
                            color: r.get(2)?,
                            is_default: r.get::<_, i64>(3).unwrap_or(0) != 0,
                            created_at: r.get(4)?,
                            updated_at: r.get(5)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    pub fn default_browser_profile(&self) -> Result<Option<BrowserProfile>> {
        self.with_read_conn(|c| {
            let row = c
                .query_row(
                    "SELECT id, name, color, is_default, created_at, updated_at FROM browser_profiles WHERE is_default != 0 ORDER BY updated_at DESC LIMIT 1",
                    [],
                    |r| {
                        Ok(BrowserProfile {
                            id: r.get(0)?,
                            name: r.get(1)?,
                            color: r.get(2)?,
                            is_default: r.get::<_, i64>(3).unwrap_or(0) != 0,
                            created_at: r.get(4)?,
                            updated_at: r.get(5)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    pub fn save_browser_profile(&self, p: &BrowserProfile) -> Result<()> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        if p.is_default {
            tx.execute(
                "UPDATE browser_profiles SET is_default = 0 WHERE id != ?1 AND is_default != 0",
                params![p.id],
            )?;
        }
        tx.execute(
            "INSERT INTO browser_profiles(id, name, color, is_default, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               color = excluded.color,
               is_default = excluded.is_default,
               updated_at = excluded.updated_at",
            params![p.id, p.name, p.color, i64::from(p.is_default), p.created_at, p.updated_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_browser_profile(&self, id: &str) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM browser_profiles WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn list_browser_bookmarks(&self) -> Result<Vec<BrowserBookmark>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT id, kind, title, url, parent_id, position, created_at, updated_at
                 FROM browser_bookmarks
                 ORDER BY position ASC, created_at ASC",
            )?;
            let rows = st.query_map([], |r| {
                Ok(BrowserBookmark {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    title: r.get(2)?,
                    url: r.get(3)?,
                    parent_id: r.get(4)?,
                    position: r.get(5)?,
                    created_at: r.get(6)?,
                    updated_at: r.get(7)?,
                })
            })?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    pub fn get_browser_bookmark(&self, id: &str) -> Result<Option<BrowserBookmark>> {
        self.with_read_conn(|c| {
            let row = c
                .query_row(
                    "SELECT id, kind, title, url, parent_id, position, created_at, updated_at FROM browser_bookmarks WHERE id = ?1",
                    params![id],
                    |r| {
                        Ok(BrowserBookmark {
                            id: r.get(0)?,
                            kind: r.get(1)?,
                            title: r.get(2)?,
                            url: r.get(3)?,
                            parent_id: r.get(4)?,
                            position: r.get(5)?,
                            created_at: r.get(6)?,
                            updated_at: r.get(7)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    pub fn save_browser_bookmark(&self, b: &BrowserBookmark) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO browser_bookmarks(id, kind, title, url, parent_id, position, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               kind = excluded.kind,
               title = excluded.title,
               url = excluded.url,
               parent_id = excluded.parent_id,
               position = excluded.position,
               updated_at = excluded.updated_at",
            params![b.id, b.kind, b.title, b.url, b.parent_id, b.position, b.created_at, b.updated_at],
        )?;
        Ok(())
    }

    pub fn delete_browser_bookmark(&self, id: &str) -> Result<()> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM browser_bookmarks WHERE parent_id = ?1", params![id])?;
        tx.execute("DELETE FROM browser_bookmarks WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    /// Record that the user allowed `caller` (and its side chats) to read `target` through `yi_session`
    pub fn grant_session_read(&self, caller: &str, target: &str, ts: i64) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO session_read_grants(caller, target, granted_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(caller, target) DO UPDATE SET granted_at = excluded.granted_at",
            params![caller, target, ts],
        )?;
        Ok(())
    }

    pub fn revoke_session_read(&self, caller: &str, target: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "DELETE FROM session_read_grants WHERE caller = ?1 AND target = ?2",
            params![caller, target],
        )?;
        Ok(())
    }

    pub fn has_session_read(&self, caller: &str, target: &str) -> Result<bool> {
        self.with_read_conn(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM session_read_grants WHERE caller = ?1 AND target = ?2",
                params![caller, target],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
    }

    /// Sessions `caller` may read: (target id, granted_at), newest grant first
    pub fn session_read_grants(&self, caller: &str) -> Result<Vec<(String, i64)>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT target, granted_at FROM session_read_grants WHERE caller = ?1 ORDER BY granted_at DESC",
            )?;
            let rows = st.query_map(params![caller], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    /// A session's queued messages (JSON array, written whole on every change); an empty queue removes the row
    pub fn save_queue(&self, id: &str, items: &str) -> Result<()> {
        let c = self.conn.lock().unwrap();
        if items == "[]" {
            c.execute("DELETE FROM queues WHERE session_id = ?1", params![id])?;
        } else {
            c.execute(
                "INSERT INTO queues(session_id, items) VALUES(?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET items = excluded.items",
                params![id, items],
            )?;
        }
        Ok(())
    }

    /// All saved queues: (session id, JSON array)
    pub fn load_queues(&self) -> Result<Vec<(String, String)>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare("SELECT session_id, items FROM queues")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    /// Delete all of a session's events (/clear); the session itself and its external principal ownership are kept.
    pub fn delete_events(&self, id: &str) -> Result<()> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM events WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM user_message_search WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM review_dispositions WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM review_submitted_findings WHERE session_id = ?1", params![id])?;
        tx.execute("DELETE FROM console_pending_confirms WHERE session_id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    /// Delete events from `from_seq` (inclusive) onward for `session.rewind`.
    pub fn truncate_events_from(&self, id: &str, from_seq: i64) -> Result<usize> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let n = tx.execute(
            "DELETE FROM events WHERE session_id = ?1 AND seq >= ?2",
            params![id, from_seq],
        )?;
        tx.execute(
            "DELETE FROM user_message_search WHERE session_id = ?1 AND seq >= ?2",
            params![id, from_seq],
        )?;
        tx.commit()?;
        Ok(n)
    }

    /// Atomically truncate events from `from_seq` (inclusive) onward and persist the updated
    /// `SessionInfo` inside a single SQLite transaction (used by `session.rewind`).
    pub fn truncate_events_and_save_session(
        &self,
        id: &str,
        from_seq: i64,
        info: &SessionInfo,
    ) -> Result<usize> {
        let info_json = serde_json::to_string(info)?;
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let n = tx.execute(
            "DELETE FROM events WHERE session_id = ?1 AND seq >= ?2",
            params![id, from_seq],
        )?;
        tx.execute(
            "DELETE FROM user_message_search WHERE session_id = ?1 AND seq >= ?2",
            params![id, from_seq],
        )?;
        tx.execute(
            "INSERT INTO sessions(id, info) VALUES(?1, ?2)
             ON CONFLICT(id) DO UPDATE SET info = excluded.info",
            params![info.id, info_json],
        )?;
        if let Some(wt) = info.worktree.as_ref().filter(|w| !w.repo_root.is_empty()) {
            if !info.cwd.is_empty() {
                tx.execute(
                    "INSERT OR REPLACE INTO worktree_history(worktree_cwd, repo_root) VALUES(?1, ?2)",
                    params![info.cwd, wt.repo_root],
                )?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Read persisted events in ascending `seq` order up to an optional `up_to_seq` (inclusive).
    pub fn events_up_to(&self, session_id: &str, up_to_seq: Option<i64>, limit: usize) -> Result<Vec<Event>> {
        let raw_rows: Vec<(i64, i64, String)> = self.with_read_conn(|c| {
            if let Some(max_s) = up_to_seq {
                let mut st = c.prepare(
                    "SELECT seq, ts, body FROM events WHERE session_id = ?1 AND seq <= ?2 ORDER BY seq DESC LIMIT ?3",
                )?;
                let rows = st.query_map(params![session_id, max_s, limit as i64], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            } else {
                let mut st = c.prepare(
                    "SELECT seq, ts, body FROM events WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2",
                )?;
                let rows = st.query_map(params![session_id, limit as i64], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
        })?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (seq, ts, raw) in raw_rows.into_iter().rev() {
            if let Ok(body) = serde_json::from_str(&raw) {
                out.push(Event { seq, ts, body });
            }
        }
        Ok(out)
    }

    /// Persist a pending `yi_console` / external MCP L2 confirmation request so it survives daemon restarts.
    pub fn save_console_pending_confirm(&self, item: &PendingConsoleConfirm) -> Result<()> {
        let args_json = serde_json::to_string(&item.args)?;
        self.conn.lock().unwrap().execute(
            "INSERT INTO console_pending_confirms(
                confirm_id, session_id, domain, action, summary, args_json, created_at,
                principal_id, client_name, cwd, tier
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(confirm_id) DO UPDATE SET
               summary = excluded.summary,
               args_json = excluded.args_json,
               principal_id = excluded.principal_id,
               client_name = excluded.client_name,
               cwd = excluded.cwd,
               tier = excluded.tier",
            params![
                item.confirm_id,
                item.session_id,
                item.domain,
                item.action,
                item.summary,
                args_json,
                item.created_at,
                item.principal_id.as_deref().unwrap_or(""),
                item.client_name.as_deref().unwrap_or(""),
                item.cwd.as_deref().unwrap_or(""),
                item.tier.map(|t| t.as_str()).unwrap_or(""),
            ],
        )?;
        Ok(())
    }

    /// Delete a resolved or orphaned confirmation request.
    pub fn delete_console_pending_confirm(&self, confirm_id: &str) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "DELETE FROM console_pending_confirms WHERE confirm_id = ?1",
            params![confirm_id],
        )?;
        Ok(())
    }

    /// Load all persisted `yi_console` L2 confirmation requests in creation order.
    pub fn load_console_pending_confirms(&self) -> Result<Vec<PendingConsoleConfirm>> {
        type Row = (String, String, String, String, String, String, i64, String, String, String, String);
        let raw_rows: Vec<Row> = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT confirm_id, session_id, domain, action, summary, args_json, created_at,
                        principal_id, client_name, cwd, tier
                 FROM console_pending_confirms
                 ORDER BY created_at ASC",
            )?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get::<_, String>(7).unwrap_or_default(),
                    r.get::<_, String>(8).unwrap_or_default(),
                    r.get::<_, String>(9).unwrap_or_default(),
                    r.get::<_, String>(10).unwrap_or_default(),
                ))
            })?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })?;
        let non_empty = |s: String| (!s.trim().is_empty()).then_some(s);
        Ok(raw_rows
            .into_iter()
            .map(
                |(
                    confirm_id,
                    session_id,
                    domain,
                    action,
                    summary,
                    args_raw,
                    created_at,
                    principal_id,
                    client_name,
                    cwd,
                    tier_raw,
                )| {
                    let args: serde_json::Value =
                        serde_json::from_str(&args_raw).unwrap_or_else(|_| serde_json::json!({}));
                    PendingConsoleConfirm {
                        confirm_id,
                        session_id,
                        domain,
                        action,
                        summary,
                        args,
                        created_at,
                        principal_id: non_empty(principal_id),
                        client_name: non_empty(client_name),
                        cwd: non_empty(cwd),
                        tier: ExternalMcpTier::parse(&tier_raw),
                    }
                },
            )
            .collect())
    }

    /// Look up a cached completed idempotent capability result.
    pub fn get_idempotency(
        &self,
        principal_id: &str,
        action: &str,
        key: &str,
    ) -> Result<Option<IdempotencyRecord>> {
        let c = self.conn.lock().unwrap();
        let row = c
            .query_row(
                "SELECT request_hash, response_json
                 FROM capability_idempotency
                 WHERE principal_id = ?1 AND action = ?2 AND idempotency_key = ?3",
                params![principal_id, action, key],
                |r| {
                    Ok(IdempotencyRecord {
                        request_hash: r.get(0)?,
                        response_json: r.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Cache a completed idempotent capability result.
    pub fn put_idempotency(
        &self,
        principal_id: &str,
        action: &str,
        key: &str,
        request_hash: &str,
        response_json: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO capability_idempotency(
                principal_id, action, idempotency_key, request_hash, response_json, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(principal_id, action, idempotency_key) DO UPDATE SET
               request_hash = excluded.request_hash,
               response_json = excluded.response_json,
               updated_at = excluded.updated_at",
            params![principal_id, action, key, request_hash, response_json, now_ms],
        )?;
        Ok(())
    }

    /// Prune expired cached idempotency results older than `cutoff_ms`.
    pub fn prune_idempotency(&self, cutoff_ms: i64) -> Result<usize> {
        let n = self.conn.lock().unwrap().execute(
            "DELETE FROM capability_idempotency WHERE updated_at < ?1",
            params![cutoff_ms],
        )?;
        Ok(n)
    }

    pub fn record_principal_resource(
        &self,
        principal_id: &str,
        resource_kind: &str,
        resource_id: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR IGNORE INTO external_principal_resources(principal_id, resource_kind, resource_id, created_at)
             VALUES(?1, ?2, ?3, ?4)",
            params![principal_id, resource_kind, resource_id, now_ms],
        )?;
        Ok(())
    }

    pub fn resource_owner(&self, resource_kind: &str, resource_id: &str) -> Result<Option<String>> {
        let owner: Option<String> = self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT principal_id FROM external_principal_resources
                 WHERE resource_kind = ?1 AND resource_id = ?2
                 LIMIT 1",
                params![resource_kind, resource_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(owner)
    }

    pub fn save_collab_run(&self, run: &crate::collab::types::CollabRun) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO collab_runs(
                id, principal_id, parent_session_id, hub_session_id, title, base_cwd, status, created_at, updated_at, archived_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
               hub_session_id = excluded.hub_session_id,
               title = excluded.title,
               status = excluded.status,
               updated_at = excluded.updated_at,
               archived_at = excluded.archived_at",
            params![
                run.id,
                run.principal_id,
                run.parent_session_id,
                run.hub_session_id,
                run.title,
                run.base_cwd,
                run.status.as_str(),
                run.created_at,
                run.updated_at,
                run.archived_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_collab_run(&self, run_id: &str) -> Result<Option<crate::collab::types::CollabRun>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT id, principal_id, parent_session_id, hub_session_id, title, base_cwd, status, created_at, updated_at, archived_at
                 FROM collab_runs WHERE id = ?1",
                params![run_id],
                row_to_collab_run,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_collab_runs(
        &self,
        principal_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> Result<Vec<crate::collab::types::CollabRun>> {
        let c = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let lim = limit.clamp(1, 200) as i64;
        if let Some(pid) = principal_id {
            let sql = if include_archived {
                "SELECT id, principal_id, parent_session_id, hub_session_id, title, base_cwd, status, created_at, updated_at, archived_at
                 FROM collab_runs WHERE principal_id = ?1 ORDER BY updated_at DESC LIMIT ?2"
            } else {
                "SELECT id, principal_id, parent_session_id, hub_session_id, title, base_cwd, status, created_at, updated_at, archived_at
                 FROM collab_runs WHERE principal_id = ?1 AND status != 'archived' ORDER BY updated_at DESC LIMIT ?2"
            };
            let mut st = c.prepare(sql)?;
            for row in st.query_map(params![pid, lim], row_to_collab_run)? {
                out.push(row?);
            }
        } else {
            let sql = if include_archived {
                "SELECT id, principal_id, parent_session_id, hub_session_id, title, base_cwd, status, created_at, updated_at, archived_at
                 FROM collab_runs ORDER BY updated_at DESC LIMIT ?1"
            } else {
                "SELECT id, principal_id, parent_session_id, hub_session_id, title, base_cwd, status, created_at, updated_at, archived_at
                 FROM collab_runs WHERE status != 'archived' ORDER BY updated_at DESC LIMIT ?1"
            };
            let mut st = c.prepare(sql)?;
            for row in st.query_map(params![lim], row_to_collab_run)? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn save_collab_task(&self, task: &crate::collab::types::CollabTask) -> Result<()> {
        let artifacts_json = serde_json::to_string(&task.artifacts)?;
        self.conn.lock().unwrap().execute(
            "INSERT INTO collab_tasks(
                id, run_id, title, prompt, agent, model, effort, permission_mode, read_only, read_scope,
                workspace_mode, workspace_source, base_cwd, worktree_path, worktree_branch,
                base_commit, snapshot_commit, notify_parent, status, outcome, latest_attempt_id, summary, artifacts_json,
                last_error, created_at, updated_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title,
               prompt = excluded.prompt,
               agent = excluded.agent,
               model = excluded.model,
               effort = excluded.effort,
               permission_mode = excluded.permission_mode,
               worktree_path = excluded.worktree_path,
               worktree_branch = excluded.worktree_branch,
               base_commit = excluded.base_commit,
               snapshot_commit = excluded.snapshot_commit,
               notify_parent = excluded.notify_parent,
               status = excluded.status,
               outcome = excluded.outcome,
               latest_attempt_id = excluded.latest_attempt_id,
               summary = excluded.summary,
               artifacts_json = excluded.artifacts_json,
               last_error = excluded.last_error,
               updated_at = excluded.updated_at",
            params![
                task.id,
                task.run_id,
                task.title,
                task.prompt,
                task.agent,
                task.model,
                task.effort,
                task.permission_mode,
                task.read_only as i64,
                task.read_scope.as_str(),
                task.workspace_mode.as_str(),
                task.workspace_source.as_str(),
                task.base_cwd,
                task.worktree_path,
                task.worktree_branch,
                task.base_commit,
                task.snapshot_commit,
                task.notify_parent as i64,
                task.status.as_str(),
                task.outcome.as_str(),
                task.latest_attempt_id,
                task.summary,
                artifacts_json,
                task.last_error,
                task.created_at,
                task.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_collab_task(&self, task_id: &str) -> Result<Option<crate::collab::types::CollabTask>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT id, run_id, title, prompt, agent, model, effort, permission_mode, read_only, read_scope,
                        workspace_mode, workspace_source, base_cwd, worktree_path, worktree_branch,
                        base_commit, snapshot_commit, notify_parent, status, outcome, latest_attempt_id, summary, artifacts_json,
                        last_error, created_at, updated_at
                 FROM collab_tasks WHERE id = ?1",
                params![task_id],
                row_to_collab_task,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_collab_tasks_for_run(&self, run_id: &str) -> Result<Vec<crate::collab::types::CollabTask>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, run_id, title, prompt, agent, model, effort, permission_mode, read_only, read_scope,
                    workspace_mode, workspace_source, base_cwd, worktree_path, worktree_branch,
                    base_commit, snapshot_commit, notify_parent, status, outcome, latest_attempt_id, summary, artifacts_json,
                    last_error, created_at, updated_at
             FROM collab_tasks WHERE run_id = ?1 ORDER BY created_at ASC",
        )?;
        let mut out = Vec::new();
        for row in st.query_map(params![run_id], row_to_collab_task)? {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn save_collab_attempt(&self, attempt: &crate::collab::types::CollabAttempt) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO collab_attempts(
                id, task_id, run_id, attempt_no, session_id, status, outcome,
                report_done, report_summary, last_error, created_at, updated_at, ended_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT(id) DO UPDATE SET
               status = excluded.status,
               outcome = excluded.outcome,
               report_done = excluded.report_done,
               report_summary = excluded.report_summary,
               last_error = excluded.last_error,
               updated_at = excluded.updated_at,
               ended_at = excluded.ended_at",
            params![
                attempt.id,
                attempt.task_id,
                attempt.run_id,
                attempt.attempt_no as i64,
                attempt.session_id,
                attempt.status.as_str(),
                attempt.outcome.as_str(),
                attempt.report_done as i64,
                attempt.report_summary,
                attempt.last_error,
                attempt.created_at,
                attempt.updated_at,
                attempt.ended_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_collab_attempt(&self, attempt_id: &str) -> Result<Option<crate::collab::types::CollabAttempt>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT id, task_id, run_id, attempt_no, session_id, status, outcome,
                        report_done, report_summary, last_error, created_at, updated_at, ended_at
                 FROM collab_attempts WHERE id = ?1",
                params![attempt_id],
                row_to_collab_attempt,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_collab_attempts_for_task(&self, task_id: &str) -> Result<Vec<crate::collab::types::CollabAttempt>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, task_id, run_id, attempt_no, session_id, status, outcome,
                    report_done, report_summary, last_error, created_at, updated_at, ended_at
             FROM collab_attempts WHERE task_id = ?1 ORDER BY attempt_no ASC",
        )?;
        let mut out = Vec::new();
        for row in st.query_map(params![task_id], row_to_collab_attempt)? {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_non_terminal_collab_attempts(&self) -> Result<Vec<crate::collab::types::CollabAttempt>> {
        let c = self.conn.lock().unwrap();
        let mut st = c.prepare(
            "SELECT id, task_id, run_id, attempt_no, session_id, status, outcome,
                    report_done, report_summary, last_error, created_at, updated_at, ended_at
             FROM collab_attempts WHERE status NOT IN ('completed', 'failed', 'cancelled')
             ORDER BY created_at ASC",
        )?;
        let mut out = Vec::new();
        for row in st.query_map([], row_to_collab_attempt)? {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn save_collab_question(&self, q: &crate::collab::types::CollabQuestion) -> Result<()> {
        let options_json = serde_json::to_string(&q.options)?;
        self.conn.lock().unwrap().execute(
            "INSERT INTO collab_questions(
                id, run_id, task_id, attempt_id, question, options_json, answer, status, created_at, answered_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(id) DO UPDATE SET
               answer = excluded.answer,
               status = excluded.status,
               answered_at = excluded.answered_at",
            params![
                q.id,
                q.run_id,
                q.task_id,
                q.attempt_id,
                q.question,
                options_json,
                q.answer,
                q.status,
                q.created_at,
                q.answered_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_collab_question(&self, question_id: &str) -> Result<Option<crate::collab::types::CollabQuestion>> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT id, run_id, task_id, attempt_id, question, options_json, answer, status, created_at, answered_at
                 FROM collab_questions WHERE id = ?1",
                params![question_id],
                row_to_collab_question,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_collab_questions_for_run(
        &self,
        run_id: &str,
        pending_only: bool,
    ) -> Result<Vec<crate::collab::types::CollabQuestion>> {
        let c = self.conn.lock().unwrap();
        let sql = if pending_only {
            "SELECT id, run_id, task_id, attempt_id, question, options_json, answer, status, created_at, answered_at
             FROM collab_questions WHERE run_id = ?1 AND status = 'pending' ORDER BY created_at ASC"
        } else {
            "SELECT id, run_id, task_id, attempt_id, question, options_json, answer, status, created_at, answered_at
             FROM collab_questions WHERE run_id = ?1 ORDER BY created_at ASC"
        };
        let mut st = c.prepare(sql)?;
        let mut out = Vec::new();
        for row in st.query_map(params![run_id], row_to_collab_question)? {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn cancel_pending_collab_questions_for_attempt(&self, attempt_id: &str, now_ms: i64) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "UPDATE collab_questions SET status = 'cancelled', answered_at = ?2
             WHERE attempt_id = ?1 AND status = 'pending'",
            params![attempt_id, now_ms],
        )?;
        Ok(())
    }

    // ---- Session Scheduled Tasks (`session_schedules` / `session_schedule_runs`) ----

    pub fn save_session_schedule(&self, s: &SessionSchedule) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO session_schedules(
                id, session_id, name, prompt, kind, cron_expr, overlap_policy,
                enabled, paused_reason, max_runs, run_count, consecutive_errors,
                expires_at, next_run_at, last_run_at, last_status, last_error,
                created_by, created_at, updated_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                prompt = excluded.prompt,
                kind = excluded.kind,
                cron_expr = excluded.cron_expr,
                overlap_policy = excluded.overlap_policy,
                enabled = excluded.enabled,
                paused_reason = excluded.paused_reason,
                max_runs = excluded.max_runs,
                run_count = excluded.run_count,
                consecutive_errors = excluded.consecutive_errors,
                expires_at = excluded.expires_at,
                next_run_at = excluded.next_run_at,
                last_run_at = excluded.last_run_at,
                last_status = excluded.last_status,
                last_error = excluded.last_error,
                updated_at = excluded.updated_at",
            params![
                s.id,
                s.session_id,
                s.name,
                s.prompt,
                s.kind.as_str(),
                s.cron_expr,
                s.overlap_policy.as_str(),
                if s.enabled { 1i64 } else { 0i64 },
                s.paused_reason,
                s.max_runs.map(i64::from),
                i64::from(s.run_count),
                i64::from(s.consecutive_errors),
                s.expires_at,
                s.next_run_at,
                s.last_run_at,
                s.last_status,
                s.last_error,
                s.created_by,
                s.created_at,
                s.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_session_schedule(&self, id: &str) -> Result<Option<SessionSchedule>> {
        self.with_read_conn(|c| {
            Ok(c.query_row(
                "SELECT id, session_id, name, prompt, kind, cron_expr, overlap_policy,
                        enabled, paused_reason, max_runs, run_count, consecutive_errors,
                        expires_at, next_run_at, last_run_at, last_status, last_error,
                        created_by, created_at, updated_at
                 FROM session_schedules WHERE id = ?1",
                params![id],
                row_to_session_schedule,
            )
            .optional()?)
        })
    }

    pub fn list_session_schedules(&self, session_id: Option<&str>) -> Result<Vec<SessionSchedule>> {
        self.with_read_conn(|c| {
            let mut out = Vec::new();
            if let Some(sid) = session_id {
                let mut st = c.prepare(
                    "SELECT id, session_id, name, prompt, kind, cron_expr, overlap_policy,
                            enabled, paused_reason, max_runs, run_count, consecutive_errors,
                            expires_at, next_run_at, last_run_at, last_status, last_error,
                            created_by, created_at, updated_at
                     FROM session_schedules WHERE session_id = ?1
                     ORDER BY enabled DESC, COALESCE(next_run_at, 9223372036854775807) ASC, created_at ASC",
                )?;
                for row in st.query_map(params![sid], row_to_session_schedule)? {
                    out.push(row?);
                }
            } else {
                let mut st = c.prepare(
                    "SELECT id, session_id, name, prompt, kind, cron_expr, overlap_policy,
                            enabled, paused_reason, max_runs, run_count, consecutive_errors,
                            expires_at, next_run_at, last_run_at, last_status, last_error,
                            created_by, created_at, updated_at
                     FROM session_schedules
                     ORDER BY enabled DESC, COALESCE(next_run_at, 9223372036854775807) ASC, created_at ASC",
                )?;
                for row in st.query_map([], row_to_session_schedule)? {
                    out.push(row?);
                }
            }
            Ok(out)
        })
    }

    pub fn list_enabled_session_schedules(&self) -> Result<Vec<SessionSchedule>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT id, session_id, name, prompt, kind, cron_expr, overlap_policy,
                        enabled, paused_reason, max_runs, run_count, consecutive_errors,
                        expires_at, next_run_at, last_run_at, last_status, last_error,
                        created_by, created_at, updated_at
                 FROM session_schedules WHERE enabled = 1
                 ORDER BY COALESCE(next_run_at, 9223372036854775807) ASC, created_at ASC",
            )?;
            let mut out = Vec::new();
            for row in st.query_map([], row_to_session_schedule)? {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn count_session_schedules(&self, session_id: Option<&str>) -> Result<usize> {
        self.with_read_conn(|c| {
            let count: i64 = if let Some(sid) = session_id {
                c.query_row(
                    "SELECT COUNT(*) FROM session_schedules WHERE session_id = ?1",
                    params![sid],
                    |r| r.get(0),
                )?
            } else {
                c.query_row("SELECT COUNT(*) FROM session_schedules", [], |r| r.get(0))?
            };
            Ok(count.max(0) as usize)
        })
    }

    #[allow(dead_code)]
    pub fn active_schedule_counts_by_session(&self) -> Result<HashMap<String, u32>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT session_id, COUNT(*) FROM session_schedules WHERE enabled = 1 GROUP BY session_id",
            )?;
            let mut out = HashMap::new();
            for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (sid, n) = row?;
                if n > 0 {
                    out.insert(sid, n.min(u32::MAX as i64) as u32);
                }
            }
            Ok(out)
        })
    }

    /// Return `(total_count, active_count)` of `session_schedules` per session in a single read query.
    pub fn schedule_counts_by_session(&self) -> Result<HashMap<String, (u32, u32)>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT session_id, COUNT(*), SUM(CASE WHEN enabled = 1 THEN 1 ELSE 0 END)
                 FROM session_schedules
                 GROUP BY session_id",
            )?;
            let mut out = HashMap::new();
            for row in st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })? {
                let (sid, total, active) = row?;
                if total > 0 {
                    out.insert(
                        sid,
                        (
                            total.min(u32::MAX as i64) as u32,
                            active.max(0).min(u32::MAX as i64) as u32,
                        ),
                    );
                }
            }
            Ok(out)
        })
    }

    pub fn delete_session_schedule(&self, id: &str) -> Result<bool> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute("DELETE FROM session_schedule_runs WHERE schedule_id = ?1", params![id])?;
        let deleted = tx.execute("DELETE FROM session_schedules WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn insert_session_schedule_run(&self, run: &SessionScheduleRun, keep_max: usize) -> Result<()> {
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO session_schedule_runs(
                id, schedule_id, session_id, scheduled_at, triggered_at, status, reason, manual
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                run.id,
                run.schedule_id,
                run.session_id,
                run.scheduled_at,
                run.triggered_at,
                run.status,
                run.reason,
                if run.manual { 1i64 } else { 0i64 },
            ],
        )?;
        if keep_max > 0 {
            tx.execute(
                "DELETE FROM session_schedule_runs
                 WHERE schedule_id = ?1
                   AND id NOT IN (
                       SELECT id FROM session_schedule_runs
                       WHERE schedule_id = ?1
                       ORDER BY triggered_at DESC, rowid DESC
                       LIMIT ?2
                   )",
                params![run.schedule_id, keep_max as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_session_schedule_runs(
        &self,
        schedule_id: &str,
        limit: usize,
    ) -> Result<Vec<SessionScheduleRun>> {
        self.with_read_conn(|c| {
            let lim = limit.clamp(1, 200) as i64;
            let mut st = c.prepare(
                "SELECT id, schedule_id, session_id, scheduled_at, triggered_at, status, reason, manual
                 FROM session_schedule_runs
                 WHERE schedule_id = ?1
                 ORDER BY triggered_at DESC, rowid DESC
                 LIMIT ?2",
            )?;
            let mut out = Vec::new();
            for row in st.query_map(params![schedule_id, lim], |r| {
                let manual: i64 = r.get(7)?;
                Ok(SessionScheduleRun {
                    id: r.get(0)?,
                    schedule_id: r.get(1)?,
                    session_id: r.get(2)?,
                    scheduled_at: r.get(3)?,
                    triggered_at: r.get(4)?,
                    status: r.get(5)?,
                    reason: r.get(6)?,
                    manual: manual != 0,
                })
            })? {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Persist a structured set of code-review findings submitted via `review.submit_findings`
    pub fn save_review_submitted_findings(
        &self,
        session_id: &str,
        round: u32,
        prose: &str,
        findings_json: &str,
        created_at: i64,
    ) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO review_submitted_findings(session_id, round, prose, findings_json, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id, round) DO UPDATE SET
               prose = excluded.prose,
               findings_json = excluded.findings_json,
               created_at = excluded.created_at",
            params![session_id, round as i64, prose, findings_json, created_at],
        )?;
        Ok(())
    }

    /// Latest structured findings submitted via `review.submit_findings`: `(round, prose, findings_json, created_at)`
    pub fn latest_review_submitted_findings(
        &self,
        session_id: &str,
    ) -> Result<Option<(u32, String, String, i64)>> {
        self.with_read_conn(|c| {
            let row = c
                .query_row(
                    "SELECT round, prose, findings_json, created_at
                     FROM review_submitted_findings
                     WHERE session_id = ?1
                     ORDER BY round DESC
                     LIMIT 1",
                    params![session_id],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)? as u32,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()?;
            Ok(row)
        })
    }

    /// Save or clear a review finding's disposition (`open` removes the override row)
    pub fn set_review_disposition(
        &self,
        session_id: &str,
        finding_id: &str,
        status: &str,
        note: &str,
        ref_id: Option<&str>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap();
        if status == "open" && note.trim().is_empty() {
            c.execute(
                "DELETE FROM review_dispositions WHERE session_id = ?1 AND finding_id = ?2",
                params![session_id, finding_id],
            )?;
        } else {
            c.execute(
                "INSERT INTO review_dispositions(session_id, finding_id, status, note, ref_id, updated_by, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(session_id, finding_id) DO UPDATE SET
                   status = excluded.status,
                   note = excluded.note,
                   ref_id = excluded.ref_id,
                   updated_by = excluded.updated_by,
                   updated_at = excluded.updated_at",
                params![
                    session_id,
                    finding_id,
                    status,
                    note,
                    ref_id.unwrap_or(""),
                    updated_by,
                    updated_at
                ],
            )?;
        }
        Ok(())
    }

    /// All persisted review finding dispositions for a review side chat
    pub fn review_dispositions(&self, session_id: &str) -> Result<HashMap<String, ReviewFindingDisposition>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT finding_id, status, note, ref_id, updated_by, updated_at
                 FROM review_dispositions
                 WHERE session_id = ?1",
            )?;
            let rows = st.query_map(params![session_id], |r| {
                let fid = r.get::<_, String>(0)?;
                let status = r.get::<_, String>(1)?;
                let note = r.get::<_, String>(2)?;
                let ref_id = r.get::<_, String>(3)?;
                let updated_by = r.get::<_, String>(4)?;
                let updated_at = r.get::<_, i64>(5)?;
                Ok((
                    fid,
                    ReviewFindingDisposition {
                        status,
                        note,
                        ref_id: (!ref_id.is_empty()).then_some(ref_id),
                        updated_by,
                        updated_at,
                    },
                ))
            })?;
            let mut out = HashMap::new();
            for r in rows {
                if let Ok((k, v)) = r {
                    out.insert(k, v);
                }
            }
            Ok(out)
        })
    }

    pub fn append_event(&self, session_id: &str, ev: &Event) -> Result<()> {
        let kind = ev.body.kind_str();
        let body_json = serde_json::to_string(&ev.body)?;
        let search_entry = match &ev.body {
            EventBody::UserMessage { text, origin, .. } => {
                clean_user_message_for_search(text, origin.as_deref())
            }
            _ => None,
        };
        let mut c = self.conn.lock().unwrap();
        if let Some((clean, lower)) = search_entry {
            let tx = c.transaction()?;
            {
                let mut st = tx.prepare_cached(
                    "INSERT OR REPLACE INTO events(session_id, seq, ts, kind, body) VALUES(?1, ?2, ?3, ?4, ?5)",
                )?;
                st.execute(params![session_id, ev.seq, ev.ts, kind, body_json])?;
            }
            {
                let mut st = tx.prepare_cached(
                    "INSERT OR REPLACE INTO user_message_search(session_id, seq, ts, text, text_lower)
                     VALUES(?1, ?2, ?3, ?4, ?5)",
                )?;
                st.execute(params![session_id, ev.seq, ev.ts, clean, lower])?;
            }
            tx.commit()?;
        } else {
            // Fast path for non-searchable events (95%+ of appends): attempt a fresh insert first
            // so we avoid an explicit transaction and redundant `DELETE FROM user_message_search`.
            // Only when `(session_id, seq)` already existed (overwrite) do we replace the row and
            // clean any stale `user_message_search` entry atomically.
            let inserted = {
                let mut st = c.prepare_cached(
                    "INSERT OR IGNORE INTO events(session_id, seq, ts, kind, body) VALUES(?1, ?2, ?3, ?4, ?5)",
                )?;
                st.execute(params![session_id, ev.seq, ev.ts, kind, body_json])?
            };
            if inserted == 0 {
                let tx = c.transaction()?;
                {
                    let mut st = tx.prepare_cached(
                        "INSERT OR REPLACE INTO events(session_id, seq, ts, kind, body) VALUES(?1, ?2, ?3, ?4, ?5)",
                    )?;
                    st.execute(params![session_id, ev.seq, ev.ts, kind, body_json])?;
                }
                {
                    let mut st = tx.prepare_cached(
                        "DELETE FROM user_message_search WHERE session_id = ?1 AND seq = ?2",
                    )?;
                    st.execute(params![session_id, ev.seq])?;
                }
                tx.commit()?;
            }
        }
        Ok(())
    }

    /// Events with seq > since, at most limit (ascending by seq)
    pub fn events_since(&self, session_id: &str, since: i64, limit: usize) -> Result<Vec<Event>> {
        let raw_rows: Vec<(i64, i64, String)> = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, body FROM events WHERE session_id = ?1 AND seq > ?2
                 ORDER BY seq ASC LIMIT ?3",
            )?;
            let rows = st.query_map(params![session_id, since, limit as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (seq, ts, body) in raw_rows {
            if let Ok(body) = serde_json::from_str::<EventBody>(&body) {
                out.push(Event { seq, ts, body });
            }
        }
        Ok(out)
    }

    /// Events with `seq > since`, at most `limit` (ascending by seq), plus whether more rows exist beyond `limit`.
    pub fn events_since_bounded(
        &self,
        session_id: &str,
        since: i64,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        if limit == 0 {
            let more = self.with_read_conn(|c| {
                let exists: i64 = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2 LIMIT 1)",
                    params![session_id, since],
                    |r| r.get(0),
                )?;
                Ok(exists != 0)
            })?;
            return Ok((Vec::new(), more));
        }
        let mut raw_rows: Vec<(i64, i64, String)> = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, body FROM events WHERE session_id = ?1 AND seq > ?2
                 ORDER BY seq ASC LIMIT ?3",
            )?;
            let rows = st.query_map(params![session_id, since, limit as i64 + 1], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let more = raw_rows.len() > limit;
        raw_rows.truncate(limit);
        let mut out = Vec::with_capacity(raw_rows.len());
        for (seq, ts, body) in raw_rows {
            if let Ok(body) = serde_json::from_str::<EventBody>(&body) {
                out.push(Event { seq, ts, body });
            }
        }
        Ok((out, more))
    }

    /// Append a JSON array `[...]` of events with `seq > since` directly into `out`, returning the max `seq` emitted.
    /// Zero per-event `String` allocations and zero `serde_json` lexing on non-handoff rows.
    pub fn append_events_since_json(
        &self,
        session_id: &str,
        since: i64,
        limit: usize,
        out: &mut String,
    ) -> Result<i64> {
        let raw_rows: Vec<(i64, i64, String, String)> = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, kind, body FROM events WHERE session_id = ?1 AND seq > ?2
                 ORDER BY seq ASC LIMIT ?3",
            )?;
            let rows = st.query_map(params![session_id, since, limit as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let extra: usize = raw_rows.iter().map(|(_, _, _, b)| b.len() + 40).sum();
        out.reserve(extra + 2);
        out.push('[');
        let mut first = true;
        let mut max_seq = 0i64;
        for (seq, ts, kind, body) in &raw_rows {
            let mark = out.len();
            if !first {
                out.push(',');
            }
            if append_raw_event_json(out, *seq, *ts, kind, body) {
                first = false;
                if *seq > max_seq {
                    max_seq = *seq;
                }
            } else {
                out.truncate(mark);
            }
        }
        out.push(']');
        Ok(max_seq)
    }

    /// Append a JSON array `[...]` of up to `limit` events with `seq > since` directly into `out`,
    /// returning `(has_more, max_seq)` so bulk incremental catch-up can detect truncation without extra queries.
    pub fn append_events_since_bounded_json(
        &self,
        session_id: &str,
        since: i64,
        limit: usize,
        out: &mut String,
    ) -> Result<(bool, i64)> {
        if limit == 0 {
            let more = self.with_read_conn(|c| {
                let exists: i64 = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND seq > ?2 LIMIT 1)",
                    params![session_id, since],
                    |r| r.get(0),
                )?;
                Ok(exists != 0)
            })?;
            out.push_str("[]");
            return Ok((more, 0));
        }
        let mut raw_rows: Vec<(i64, i64, String, String)> = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, kind, body FROM events WHERE session_id = ?1 AND seq > ?2
                 ORDER BY seq ASC LIMIT ?3",
            )?;
            let rows = st.query_map(params![session_id, since, limit as i64 + 1], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let more = raw_rows.len() > limit;
        raw_rows.truncate(limit);
        let extra: usize = raw_rows.iter().map(|(_, _, _, b)| b.len() + 40).sum();
        out.reserve(extra + 2);
        out.push('[');
        let mut first = true;
        let mut max_seq = 0i64;
        for (seq, ts, kind, body) in &raw_rows {
            let mark = out.len();
            if !first {
                out.push(',');
            }
            if append_raw_event_json(out, *seq, *ts, kind, body) {
                first = false;
                if *seq > max_seq {
                    max_seq = *seq;
                }
            } else {
                out.truncate(mark);
            }
        }
        out.push(']');
        Ok((more, max_seq))
    }

    pub fn last_plan(&self, session_id: &str) -> Result<Option<EventBody>> {
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let body: Option<String> = self.with_read_conn(|c| {
            let sql = if backfilled {
                "SELECT body FROM events WHERE session_id = ?1 AND kind = 'plan'
                 ORDER BY seq DESC LIMIT 1"
            } else {
                "SELECT body FROM events
                 WHERE session_id = ?1 AND (kind = 'plan' OR (kind = '' AND json_extract(body, '$.kind') = 'plan'))
                 ORDER BY seq DESC LIMIT 1"
            };
            Ok(c.query_row(sql, [session_id], |r| r.get(0)).optional()?)
        })?;
        Ok(body.and_then(|body| serde_json::from_str(&body).ok()))
    }

    /// The last limit events with seq < before (ascending by seq), and whether there are older ones.
    /// `before = None` means the latest; `limit = 0` checks whether any event exists without loading rows.
    pub fn events_tail(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<(Vec<Event>, bool)> {
        let before_seq = before.unwrap_or(i64::MAX);
        if limit == 0 {
            let more = self.with_read_conn(|c| {
                let exists: i64 = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND seq < ?2 LIMIT 1)",
                    params![session_id, before_seq],
                    |r| r.get(0),
                )?;
                Ok(exists != 0)
            })?;
            return Ok((Vec::new(), more));
        }
        let mut raw = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, body FROM events WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = st.query_map(
                params![session_id, before_seq, limit as i64 + 1],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let more = raw.len() > limit;
        raw.truncate(limit);
        let mut out: Vec<Event> = raw
            .into_iter()
            .rev()
            .filter_map(|(seq, ts, body)| {
                serde_json::from_str::<EventBody>(&body).ok().map(|body| Event { seq, ts, body })
            })
            .collect();
        out.sort_by_key(|e| e.seq);
        Ok((out, more))
    }

    /// Append a JSON array `[...]` of the last `limit` events with `seq < before` directly into `out`.
    /// Returns `(has_more, max_seq)`. `limit == 0` emits `[]` and checks existence without reading payloads.
    pub fn append_events_tail_json(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
        out: &mut String,
    ) -> Result<(bool, i64)> {
        let before_seq = before.unwrap_or(i64::MAX);
        if limit == 0 {
            let more = self.with_read_conn(|c| {
                let exists: i64 = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND seq < ?2 LIMIT 1)",
                    params![session_id, before_seq],
                    |r| r.get(0),
                )?;
                Ok(exists != 0)
            })?;
            out.push_str("[]");
            return Ok((more, 0));
        }
        let mut raw = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, kind, body FROM events WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = st.query_map(
                params![session_id, before_seq, limit as i64 + 1],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let more = raw.len() > limit;
        raw.truncate(limit);
        let extra: usize = raw.iter().map(|(_, _, _, b)| b.len() + 40).sum();
        out.reserve(extra + 2);
        out.push('[');
        let mut first = true;
        let mut max_seq = 0i64;
        for (seq, ts, kind, body) in raw.iter().rev() {
            let mark = out.len();
            if !first {
                out.push(',');
            }
            if append_raw_event_json(out, *seq, *ts, kind, body) {
                first = false;
                if *seq > max_seq {
                    max_seq = *seq;
                }
            } else {
                out.truncate(mark);
            }
        }
        out.push(']');
        Ok((more, max_seq))
    }

    /// The last `limit` events with `seq < before` serialized directly as raw JSON objects.
    /// `limit = 0` checks whether any event exists (`hasMore`) without reading row payloads.
    #[cfg(test)]
    pub fn events_tail_raw(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<(Vec<Box<RawValue>>, bool)> {
        let before_seq = before.unwrap_or(i64::MAX);
        if limit == 0 {
            let more = self.with_read_conn(|c| {
                let exists: i64 = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND seq < ?2 LIMIT 1)",
                    params![session_id, before_seq],
                    |r| r.get(0),
                )?;
                Ok(exists != 0)
            })?;
            return Ok((Vec::new(), more));
        }
        let mut raw = self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT seq, ts, kind, body FROM events WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = st.query_map(
                params![session_id, before_seq, limit as i64 + 1],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let more = raw.len() > limit;
        raw.truncate(limit);
        let out: Vec<Box<RawValue>> = raw
            .into_iter()
            .rev()
            .filter_map(|(seq, ts, kind, body)| raw_event_json(seq, ts, &kind, &body))
            .collect();
        Ok((out, more))
    }

    /// Return `(max_user_seq, max_turn_end_seq, max_error_seq)` strictly after `after_seq` for `session_id`.
    /// Used by `wait_until_settled` so startup `Idle` or earlier queued turns are never mistaken for completion.
    pub fn turn_settle_seqs(
        &self,
        session_id: &str,
        after_seq: i64,
    ) -> Result<(Option<i64>, Option<i64>, Option<i64>)> {
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        self.with_read_conn(|c| {
            let sql = if backfilled {
                "SELECT
                   (SELECT MAX(seq) FROM events WHERE session_id = ?1 AND kind = 'user_message' AND seq > ?2),
                   (SELECT MAX(seq) FROM events WHERE session_id = ?1 AND kind = 'turn_end' AND seq > ?2),
                   (SELECT MAX(seq) FROM events WHERE session_id = ?1 AND kind = 'error' AND seq > ?2)"
            } else {
                "SELECT
                   MAX(CASE WHEN kind = 'user_message' OR (kind = '' AND json_extract(body, '$.kind') = 'user_message') THEN seq END),
                   MAX(CASE WHEN kind = 'turn_end' OR (kind = '' AND json_extract(body, '$.kind') = 'turn_end') THEN seq END),
                   MAX(CASE WHEN kind = 'error' OR (kind = '' AND json_extract(body, '$.kind') = 'error') THEN seq END)
                 FROM events
                 WHERE session_id = ?1 AND seq > ?2"
            };
            let row = c.query_row(sql, params![session_id, after_seq], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            })?;
            Ok(row)
        })
    }

    /// Return the newest non-empty `assistant_text` strictly after `after_seq` without forward-window truncation.
    pub fn latest_assistant_text_after(&self, session_id: &str, after_seq: i64) -> Result<Option<String>> {
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let raw_rows: Vec<String> = self.with_read_conn(|c| {
            let sql = if backfilled {
                "SELECT body FROM events
                 WHERE session_id = ?1 AND kind = 'assistant_text' AND seq > ?2
                 ORDER BY seq DESC
                 LIMIT 16"
            } else {
                "SELECT body FROM events
                 WHERE session_id = ?1 AND seq > ?2
                   AND (kind = 'assistant_text' OR (kind = '' AND json_extract(body, '$.kind') = 'assistant_text'))
                 ORDER BY seq DESC
                 LIMIT 16"
            };
            let mut st = c.prepare(sql)?;
            let rows = st.query_map(params![session_id, after_seq], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for raw in raw_rows {
            if let Ok(EventBody::AssistantText { text, .. }) = serde_json::from_str::<EventBody>(&raw) {
                let t = text.trim();
                if !t.is_empty() {
                    return Ok(Some(t.to_string()));
                }
            }
        }
        Ok(None)
    }

    /// Number of user messages recorded in the session
    pub fn count_user_messages(&self, session_id: &str) -> Result<u32> {
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        self.with_read_conn(|c| {
            let sql = if backfilled {
                "SELECT COUNT(*) FROM events WHERE session_id = ?1 AND kind = 'user_message'"
            } else {
                "SELECT COUNT(*) FROM events
                 WHERE session_id = ?1
                   AND (kind = 'user_message' OR (kind = '' AND json_extract(body, '$.kind') = 'user_message'))"
            };
            let n: i64 = c.query_row(sql, params![session_id], |r| r.get(0))?;
            Ok(n as u32)
        })
    }

    /// Lightweight summaries of all user messages in a session, in ascending seq order
    pub fn user_messages(&self, session_id: &str) -> Result<Vec<UserMessageSummary>> {
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let raw_rows: Vec<(i64, i64, String)> = self.with_read_conn(|c| {
            let sql = if backfilled {
                "SELECT seq, ts, body FROM events
                 WHERE session_id = ?1 AND kind = 'user_message'
                 ORDER BY seq ASC"
            } else {
                "SELECT seq, ts, body FROM events
                 WHERE session_id = ?1
                   AND (kind = 'user_message' OR (kind = '' AND json_extract(body, '$.kind') = 'user_message'))
                 ORDER BY seq ASC"
            };
            let mut st = c.prepare(sql)?;
            let rows = st.query_map(params![session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (seq, ts, raw) in raw_rows {
            if let Ok(EventBody::UserMessage { text, images, origin }) = serde_json::from_str::<EventBody>(&raw) {
                out.push(UserMessageSummary {
                    seq,
                    ts,
                    text,
                    images: images.len() as u32,
                    origin,
                });
            }
        }
        Ok(out)
    }

    pub fn max_seq(&self, session_id: &str) -> Result<i64> {
        self.with_read_conn(|c| {
            let v: Option<i64> = c
                .query_row(
                    "SELECT MAX(seq) FROM events WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            Ok(v.unwrap_or(0))
        })
    }

    /// Fetch `MAX(seq)` for every session that has persisted events in a single batch query.
    pub fn max_seqs_by_session(&self) -> Result<HashMap<String, i64>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare("SELECT session_id, MAX(seq) FROM events GROUP BY session_id")?;
            let mut rows = st.query([])?;
            let mut out = HashMap::new();
            while let Some(r) = rows.next()? {
                let sid: String = r.get(0)?;
                let seq: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
                out.insert(sid, seq);
            }
            Ok(out)
        })
    }

    /// Recompute the real last activity timestamp when trailing `account_switched` events inflated `updated_at`.
    pub fn repaired_updated_at(
        &self,
        session_id: &str,
        created_at: i64,
        current_updated_at: i64,
    ) -> Result<Option<i64>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare("SELECT ts, body FROM events WHERE session_id = ?1 ORDER BY seq DESC")?;
            let mut rows = st.query(params![session_id])?;
            let mut saw_account_switch = false;
            let mut saw_exit = false;
            let mut exit_err_msg: Option<String> = None;
            let mut last_real_ts: Option<i64> = None;

            while let Some(row) = rows.next()? {
                let ts: i64 = row.get(0)?;
                let raw: String = row.get(1)?;
                let Ok(body) = serde_json::from_str::<EventBody>(&raw) else {
                    continue;
                };
                match body {
                    EventBody::AccountSwitched { .. } => {
                        saw_account_switch = true;
                    }
                    EventBody::Status {
                        status: yi_proto::SessionStatus::Exited | yi_proto::SessionStatus::Error,
                        message,
                        ..
                    } => {
                        saw_exit = true;
                        if let Some(m) = message {
                            exit_err_msg = Some(m);
                        }
                    }
                    EventBody::Error { message, .. } if exit_err_msg.as_deref() == Some(message.as_str()) => {
                        exit_err_msg = None;
                    }
                    EventBody::PermissionResolved { option_id, .. } if saw_exit && option_id == "cancelled" => {}
                    EventBody::Interrupted { reason } if reason == "restart" => {}
                    _ => {
                        last_real_ts = Some(ts);
                        break;
                    }
                }
            }
            if !saw_account_switch {
                return Ok(None);
            }
            let restored = last_real_ts.unwrap_or(created_at);
            Ok((current_updated_at > restored).then_some(restored))
        })
    }

    pub fn log_usage(
        &self,
        session_id: &str,
        tool: &str,
        ts: i64,
        u: &Usage,
        cwd: &str,
        model: &str,
        external_id: &str,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap();
        c.execute(
            "INSERT INTO usage_log(
                 session_id, tool, ts,
                 input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                 cost_usd, credits, cwd, model, external_id
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                session_id,
                tool,
                ts,
                u.input_tokens as i64,
                u.output_tokens as i64,
                u.cache_read_tokens as i64,
                u.cache_write_tokens as i64,
                u.cost_usd,
                u.credits,
                cwd,
                model,
                external_id
            ],
        )?;
        Ok(())
    }

    /// Returns (ts, tool, usage) records for daily aggregation in stats
    pub fn usage_rows(&self, since_ms: i64) -> Result<Vec<(i64, String, Usage)>> {
        Ok(self
            .usage_rows_range(since_ms, None)?
            .into_iter()
            .map(|r| (r.ts, r.tool, r.usage))
            .collect())
    }

    /// Returns usage rows joined with session cwd/repoRoot and model within [since_ms, until_ms)
    pub fn usage_rows_range(&self, since_ms: i64, until_ms: Option<i64>) -> Result<Vec<UsageRow>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT u.ts, u.session_id, u.tool,
                        COALESCE(NULLIF(u.cwd, ''), NULLIF(json_extract(s.info, '$.worktree.repoRoot'), ''), json_extract(s.info, '$.cwd'), ''),
                        COALESCE(NULLIF(u.model, ''), json_extract(s.info, '$.model'), ''),
                        COALESCE(NULLIF(u.external_id, ''), json_extract(s.info, '$.externalId'), ''),
                        u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens,
                        u.cost_usd, u.credits
                 FROM usage_log u
                 LEFT JOIN sessions s ON s.id = u.session_id
                 WHERE u.ts >= ?1 AND (?2 IS NULL OR u.ts < ?2)
                 ORDER BY u.ts",
            )?;
            let rows = st.query_map(params![since_ms, until_ms], |r| {
                Ok(UsageRow {
                    ts: r.get(0)?,
                    session_id: r.get(1)?,
                    tool: r.get(2)?,
                    cwd: r.get(3)?,
                    model: r.get(4)?,
                    external_id: r.get(5)?,
                    usage: Usage {
                        input_tokens: r.get::<_, i64>(6)? as u64,
                        output_tokens: r.get::<_, i64>(7)? as u64,
                        cache_read_tokens: r.get::<_, i64>(8)? as u64,
                        cache_write_tokens: r.get::<_, i64>(9)? as u64,
                        cost_usd: r.get(10)?,
                        credits: r.get(11)?,
                    },
                })
            })?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    /// Map managed worktree directories (session cwd) to their parent repository root
    pub fn worktree_roots(&self) -> Result<HashMap<String, String>> {
        self.with_read_conn(|c| {
            let mut out = HashMap::new();
            {
                let mut st = c.prepare("SELECT worktree_cwd, repo_root FROM worktree_history")?;
                let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for r in rows.flatten() {
                    if !r.0.is_empty() && !r.1.is_empty() {
                        out.insert(r.0, r.1);
                    }
                }
            }
            let mut st = c.prepare(
                "SELECT json_extract(info, '$.cwd'), json_extract(info, '$.worktree.repoRoot')
                 FROM sessions
                 WHERE json_extract(info, '$.worktree.repoRoot') IS NOT NULL
                   AND json_extract(info, '$.worktree.repoRoot') != ''
                   AND json_extract(info, '$.cwd') IS NOT NULL
                   AND json_extract(info, '$.cwd') != ''",
            )?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows.flatten() {
                out.insert(r.0, r.1);
            }
            Ok(out)
        })
    }

    /// Map external agent conversation IDs to their project cwd (preserving deleted sessions from usage_log).
    /// Matches both v2 `$.agent` (`"claude"`, `"acp:copilot"`) and legacy `$.tool` + `$.acpAgentId` JSON blobs.
    pub fn tool_external_cwds(&self, tool: &str) -> Result<HashMap<String, String>> {
        self.with_read_conn(|c| {
            let mut out = HashMap::new();
            {
                let mut st = c.prepare(
                    "SELECT external_id, cwd
                     FROM usage_log
                     WHERE tool = ?1 AND external_id != '' AND cwd != ''
                     ORDER BY ts",
                )?;
                let rows = st.query_map(params![tool], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for r in rows.flatten() {
                    out.insert(r.0, r.1);
                }
            }
            let mut st = c.prepare(
                "SELECT json_extract(info, '$.externalId'),
                        COALESCE(NULLIF(json_extract(info, '$.worktree.repoRoot'), ''), json_extract(info, '$.cwd'), '')
                 FROM sessions
                 WHERE COALESCE(
                           NULLIF(json_extract(info, '$.agent'), ''),
                           CASE
                               WHEN json_extract(info, '$.tool') = 'acp'
                                AND NULLIF(json_extract(info, '$.acpAgentId'), '') IS NOT NULL
                               THEN 'acp:' || json_extract(info, '$.acpAgentId')
                               ELSE json_extract(info, '$.tool')
                           END
                       ) = ?1
                   AND json_extract(info, '$.externalId') IS NOT NULL
                   AND json_extract(info, '$.externalId') != ''",
            )?;
            let rows = st.query_map(params![tool], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows.flatten() {
                if !r.1.is_empty() {
                    out.insert(r.0, r.1);
                }
            }
            Ok(out)
        })
    }

    /// Count user_message + assistant_text events per session within [since_ms, until_ms)
    pub fn message_counts_by_session(
        &self,
        since_ms: i64,
        until_ms: Option<i64>,
        session_ids: &[String],
    ) -> Result<HashMap<String, u64>> {
        if session_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let backfilled = self.kind_backfilled.load(Ordering::Acquire);
        let kind_clause = if backfilled {
            "kind IN ('user_message', 'assistant_text')"
        } else {
            "(kind IN ('user_message', 'assistant_text') OR (kind = '' AND json_extract(body, '$.kind') IN ('user_message', 'assistant_text')))"
        };
        self.with_read_conn(|c| {
            let mut out = HashMap::new();
            for chunk in session_ids.chunks(200) {
                let placeholders = std::iter::repeat_n("?", chunk.len()).collect::<Vec<_>>().join(",");
                let since_idx = chunk.len() + 1;
                let until_idx = chunk.len() + 2;
                let sql = format!(
                    "SELECT session_id, COUNT(*)
                     FROM events
                     WHERE session_id IN ({placeholders})
                       AND ts >= ?{since_idx}
                       AND (?{until_idx} IS NULL OR ts < ?{until_idx})
                       AND {kind_clause}
                     GROUP BY session_id"
                );
                let mut st = c.prepare(&sql)?;
                let mut bind_vals: Vec<rusqlite::types::Value> = chunk
                    .iter()
                    .map(|s| rusqlite::types::Value::Text(s.clone()))
                    .collect();
                bind_vals.push(rusqlite::types::Value::Integer(since_ms));
                bind_vals.push(match until_ms {
                    Some(v) => rusqlite::types::Value::Integer(v),
                    None => rusqlite::types::Value::Null,
                });
                let rows = st.query_map(rusqlite::params_from_iter(bind_vals), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
                })?;
                for r in rows.flatten() {
                    out.insert(r.0, r.1);
                }
            }
            Ok(out)
        })
    }

    /// Inspect the latest rate-limit episode before any subsequent user turn, handoff, account switch, or clear.
    /// Returns `Some((resets_at, limit, source_reason))` when that episode stopped via `skipped:repeated`
    /// or `cancelled:user` and can therefore be restored on demand.
    pub fn last_recoverable_rate_limit(
        &self,
        session_id: &str,
    ) -> Result<Option<(Option<i64>, Option<String>, String)>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare("SELECT body FROM events WHERE session_id = ?1 ORDER BY seq DESC")?;
            let mut rows = st.query(params![session_id])?;
            let mut candidate: Option<(Option<i64>, Option<String>, String)> = None;

            while let Some(row) = rows.next()? {
                let raw: String = row.get(0)?;
                let Ok(body) = serde_json::from_str::<EventBody>(&raw) else {
                    continue;
                };
                match body {
                    EventBody::UserMessage { .. }
                    | EventBody::Handoff(_)
                    | EventBody::AccountSwitched { .. }
                    | EventBody::Cleared { .. }
                    | EventBody::Rewound { .. } => break,
                    EventBody::RateLimit {
                        phase,
                        resets_at,
                        limit,
                        reason,
                        ..
                    } => {
                        if let Some((ref mut c_resets, ref mut c_limit, _)) = candidate {
                            if phase == "hit" {
                                if c_resets.is_none() {
                                    *c_resets = resets_at;
                                }
                                if c_limit.is_none() {
                                    *c_limit = limit;
                                }
                                break;
                            }
                            break;
                        }
                        let src = match (phase.as_str(), reason.as_deref()) {
                            ("skipped", Some("repeated")) => "repeated",
                            ("cancelled", Some("user")) => "cancelled_user",
                            _ => return Ok(None),
                        };
                        candidate = Some((resets_at, limit, src.to_string()));
                        if candidate
                            .as_ref()
                            .is_some_and(|(r, l, _)| r.is_some() && l.is_some())
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Ok(candidate)
        })
    }

    /// Load persistent per-file history metadata index for a tool.
    pub fn load_history_index(&self, tool: &str) -> Result<HashMap<String, CachedHistoryRow>> {
        self.with_read_conn(|c| {
            let mut st = c.prepare(
                "SELECT path, mtime_ms, size, valid, id, cwd, title, updated_at, message_count, readable
                 FROM history_index WHERE tool = ?1",
            )?;
            let rows = st.query_map(params![tool], |r| {
                Ok(CachedHistoryRow {
                    path: r.get(0)?,
                    mtime_ms: r.get(1)?,
                    size: r.get::<_, i64>(2)?.max(0) as u64,
                    valid: r.get::<_, i64>(3)? != 0,
                    id: r.get(4)?,
                    cwd: r.get(5)?,
                    title: r.get(6)?,
                    updated_at: r.get(7)?,
                    message_count: r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u64),
                    readable: r.get::<_, i64>(9)? != 0,
                })
            })?;
            let mut out = HashMap::new();
            for r in rows.flatten() {
                out.insert(r.path.clone(), r);
            }
            Ok(out)
        })
    }

    /// Persist scanned/updated history metadata rows and prune deleted paths in one transaction.
    pub fn upsert_history_index_batch(
        &self,
        tool: &str,
        rows: &[CachedHistoryRow],
        stale_paths: &[String],
    ) -> Result<()> {
        if rows.is_empty() && stale_paths.is_empty() {
            return Ok(());
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        {
            let mut up = tx.prepare(
                "INSERT INTO history_index(tool, path, mtime_ms, size, valid, id, cwd, title, updated_at, message_count, readable)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(tool, path) DO UPDATE SET
                     mtime_ms = excluded.mtime_ms,
                     size = excluded.size,
                     valid = excluded.valid,
                     id = excluded.id,
                     cwd = excluded.cwd,
                     title = excluded.title,
                     updated_at = excluded.updated_at,
                     message_count = excluded.message_count,
                     readable = excluded.readable",
            )?;
            for r in rows {
                up.execute(params![
                    tool,
                    r.path,
                    r.mtime_ms,
                    r.size as i64,
                    if r.valid { 1 } else { 0 },
                    r.id,
                    r.cwd,
                    r.title,
                    r.updated_at,
                    r.message_count.map(|v| v as i64),
                    if r.readable { 1 } else { 0 },
                ])?;
            }
            if !stale_paths.is_empty() {
                let mut del = tx.prepare("DELETE FROM history_index WHERE tool = ?1 AND path = ?2")?;
                for p in stale_paths {
                    del.execute(params![tool, p])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load cached ACP `session/list` snapshot for a tool/account key.
    pub fn load_history_acp_cache(&self, tool: &str, account_key: &str) -> Result<Option<(i64, Vec<HistoryEntry>)>> {
        let row: Option<(i64, String)> = self.with_read_conn(|c| {
            Ok(c.query_row(
                "SELECT fetched_at, entries FROM history_acp_cache WHERE tool = ?1 AND account_key = ?2",
                params![tool, account_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
        })?;
        Ok(row.and_then(|(ts, raw)| serde_json::from_str::<Vec<HistoryEntry>>(&raw).ok().map(|e| (ts, e))))
    }

    /// Persist ACP `session/list` snapshot for instant subsequent loads.
    pub fn save_history_acp_cache(
        &self,
        tool: &str,
        account_key: &str,
        fetched_at: i64,
        entries: &[HistoryEntry],
    ) -> Result<()> {
        let json = serde_json::to_string(entries)?;
        self.conn.lock().unwrap().execute(
            "INSERT INTO history_acp_cache(tool, account_key, fetched_at, entries) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(tool, account_key) DO UPDATE SET fetched_at = excluded.fetched_at, entries = excluded.entries",
            params![tool, account_key, fetched_at, json],
        )?;
        Ok(())
    }

    /// Insert a batch of imported events atomically in a single transaction, returning the final seq.
    #[cfg(test)]
    pub fn append_events_batch(&self, session_id: &str, bodies: &[EventBody], ts: i64) -> Result<i64> {
        if bodies.is_empty() {
            return Ok(0);
        }
        let mut event_rows = Vec::with_capacity(bodies.len());
        let mut search_rows = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            let seq = (i as i64) + 1;
            event_rows.push((seq, body.kind_str(), serde_json::to_string(body)?));
            if let EventBody::UserMessage { text, origin, .. } = body {
                if let Some((clean, lower)) = clean_user_message_for_search(text, origin.as_deref()) {
                    search_rows.push((seq, clean, lower));
                }
            }
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        let mut last_seq = 0i64;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO events(session_id, seq, ts, kind, body) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (seq, kind, json) in &event_rows {
                st.execute(params![session_id, seq, ts, kind, json])?;
                last_seq = *seq;
            }
        }
        if !search_rows.is_empty() {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO user_message_search(session_id, seq, ts, text, text_lower)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (seq, clean, lower) in &search_rows {
                st.execute(params![session_id, seq, ts, clean, lower])?;
            }
        }
        tx.commit()?;
        Ok(last_seq)
    }

    /// Persist session metadata and all offline imported events in a single atomic transaction so
    /// crashes or write errors never leave an empty session without its history events.
    pub fn save_session_with_events(&self, info: &SessionInfo, bodies: &[EventBody], ts: i64) -> Result<i64> {
        let info_json = serde_json::to_string(info)?;
        let mut event_rows = Vec::with_capacity(bodies.len());
        let mut search_rows = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            let seq = (i as i64) + 1;
            event_rows.push((seq, body.kind_str(), serde_json::to_string(body)?));
            if let EventBody::UserMessage { text, origin, .. } = body {
                if let Some((clean, lower)) = clean_user_message_for_search(text, origin.as_deref()) {
                    search_rows.push((seq, clean, lower));
                }
            }
        }
        let mut c = self.conn.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO sessions(id, info) VALUES(?1, ?2)
             ON CONFLICT(id) DO UPDATE SET info = excluded.info",
            params![info.id, info_json],
        )?;
        let mut last_seq = 0i64;
        if !event_rows.is_empty() {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO events(session_id, seq, ts, kind, body) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (seq, kind, json) in &event_rows {
                st.execute(params![info.id, seq, ts, kind, json])?;
                last_seq = *seq;
            }
        }
        if !search_rows.is_empty() {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO user_message_search(session_id, seq, ts, text, text_lower)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (seq, clean, lower) in &search_rows {
                st.execute(params![info.id, seq, ts, clean, lower])?;
            }
        }
        tx.commit()?;
        Ok(last_seq)
    }
}

fn row_to_collab_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::collab::types::CollabRun> {
    let status: String = r.get(6)?;
    Ok(crate::collab::types::CollabRun {
        id: r.get(0)?,
        principal_id: r.get(1)?,
        parent_session_id: r.get(2)?,
        hub_session_id: r.get(3)?,
        title: r.get(4)?,
        base_cwd: r.get(5)?,
        status: crate::collab::types::CollabRunStatus::parse(&status),
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        archived_at: r.get(9)?,
    })
}

fn row_to_collab_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::collab::types::CollabTask> {
    let read_only: i64 = r.get(8)?;
    let read_scope: String = r.get(9)?;
    let ws_mode: String = r.get(10)?;
    let ws_src: String = r.get(11)?;
    let notify_parent: i64 = r.get(17)?;
    let status: String = r.get(18)?;
    let outcome: String = r.get(19)?;
    let artifacts_raw: String = r.get(22)?;
    let artifacts: Vec<String> = serde_json::from_str(&artifacts_raw).unwrap_or_default();
    Ok(crate::collab::types::CollabTask {
        id: r.get(0)?,
        run_id: r.get(1)?,
        title: r.get(2)?,
        prompt: r.get(3)?,
        agent: r.get(4)?,
        model: r.get(5)?,
        effort: r.get(6)?,
        permission_mode: r.get(7)?,
        read_only: read_only != 0,
        read_scope: yi_proto::CollabReadScope::parse(&read_scope).unwrap_or_default(),
        workspace_mode: crate::collab::types::CollabWorkspaceMode::parse(&ws_mode).unwrap_or_default(),
        workspace_source: crate::collab::types::CollabWorkspaceSource::parse(&ws_src).unwrap_or_default(),
        base_cwd: r.get(12)?,
        worktree_path: r.get(13)?,
        worktree_branch: r.get(14)?,
        base_commit: r.get(15)?,
        snapshot_commit: r.get(16)?,
        notify_parent: notify_parent != 0,
        status: crate::collab::types::CollabTaskStatus::parse(&status),
        outcome: crate::collab::types::CollabOutcome::parse(&outcome),
        latest_attempt_id: r.get(20)?,
        summary: r.get(21)?,
        artifacts,
        last_error: r.get(23)?,
        created_at: r.get(24)?,
        updated_at: r.get(25)?,
    })
}

fn row_to_collab_attempt(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::collab::types::CollabAttempt> {
    let attempt_no: i64 = r.get(3)?;
    let status: String = r.get(5)?;
    let outcome: String = r.get(6)?;
    let report_done: i64 = r.get(7)?;
    Ok(crate::collab::types::CollabAttempt {
        id: r.get(0)?,
        task_id: r.get(1)?,
        run_id: r.get(2)?,
        attempt_no: attempt_no.max(1) as u32,
        session_id: r.get(4)?,
        status: crate::collab::types::CollabTaskStatus::parse(&status),
        outcome: crate::collab::types::CollabOutcome::parse(&outcome),
        report_done: report_done != 0,
        report_summary: r.get(8)?,
        last_error: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
        ended_at: r.get(12)?,
    })
}

fn row_to_collab_question(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::collab::types::CollabQuestion> {
    let opts_raw: String = r.get(5)?;
    let options: Vec<String> = serde_json::from_str(&opts_raw).unwrap_or_default();
    Ok(crate::collab::types::CollabQuestion {
        id: r.get(0)?,
        run_id: r.get(1)?,
        task_id: r.get(2)?,
        attempt_id: r.get(3)?,
        question: r.get(4)?,
        options,
        answer: r.get(6)?,
        status: r.get(7)?,
        created_at: r.get(8)?,
        answered_at: r.get(9)?,
    })
}

fn row_to_session_schedule(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSchedule> {
    let kind_raw: String = r.get(4)?;
    let overlap_raw: String = r.get(6)?;
    let enabled: i64 = r.get(7)?;
    let max_runs: Option<i64> = r.get(9)?;
    let run_count: i64 = r.get(10)?;
    let consecutive_errors: i64 = r.get(11)?;
    let next_run_at: Option<i64> = r.get(13)?;
    Ok(SessionSchedule {
        id: r.get(0)?,
        session_id: r.get(1)?,
        name: r.get(2)?,
        prompt: r.get(3)?,
        kind: SessionScheduleKind::parse(&kind_raw).unwrap_or(SessionScheduleKind::Cron),
        cron_expr: r.get(5)?,
        overlap_policy: ScheduleOverlapPolicy::parse(&overlap_raw).unwrap_or_default(),
        enabled: enabled != 0,
        paused_reason: r.get(8)?,
        max_runs: max_runs.and_then(|v| u32::try_from(v).ok()),
        run_count: run_count.max(0).min(u32::MAX as i64) as u32,
        consecutive_errors: consecutive_errors.max(0).min(u32::MAX as i64) as u32,
        expires_at: r.get(12)?,
        next_run_at,
        next_run_at_iso: next_run_at.and_then(yi_bots::builtin::cron::format_local_iso),
        last_run_at: r.get(14)?,
        last_status: r.get(15)?,
        last_error: r.get(16)?,
        created_by: r.get(17)?,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
        host_timezone: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use yi_proto::*;

    #[test]
    fn model_config_cache_survives_reopen_and_distinguishes_empty_from_missing() {
        let path = std::env::temp_dir().join(format!("yi-model-cache-{}.db", uuid::Uuid::new_v4()));
        {
            let store = Store::open(&path).unwrap();
            store.save_model_config("no-parameters", &[]).unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.model_config("no-parameters").unwrap(), Some(vec![]));
            assert_eq!(store.model_config("unknown").unwrap(), None);
        }
        let _ = std::fs::remove_file(path);
    }

    fn info(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            agent: None,
            tool: ToolKind::Claude,
            mode: SessionMode::Structured,
            cwd: "/tmp".into(),
            title: "t".into(),
            title_auto: false,
            status: SessionStatus::Idle,
            external_id: None,
            created_at: 1,
            updated_at: 1,
            last_process_error_at: None,
            last_seq: 0,
            pending_permissions: 0,
            usage: Usage::default(),
            model: None,
            command: None,
            context_percent: None,
            permission_mode: None,
            effort: None,
            model_config_options: vec![],
            model_config_pending: false,
            pinned: false,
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
            worktree: None,
            queued: vec![],
            queue_paused: None,
            restart_interrupted: false,
            background_tasks: vec![],
            browser: None,
            acp_agent_id: None,
            acp_agent_name: None,
            ai_dispatched: false,
            user_taken_over: false,
            active_schedule_count: 0,
            schedule_count: Some(0),
        }
    }

    #[test]
    fn clear_keeps_session_and_seq() {
        let s = Store::open_memory().unwrap();
        s.save_session(&info("a")).unwrap();
        s.save_session(&info("b")).unwrap();
        for (sid, seq) in [("a", 1), ("a", 2), ("b", 1)] {
            let body = EventBody::UserMessage { text: "m".into(), images: vec![], origin: None };
            s.append_event(sid, &Event { seq, ts: seq, body }).unwrap();
        }
        s.delete_events("a").unwrap();
        assert!(s.events_since("a", 0, 100).unwrap().is_empty());
        assert_eq!(s.events_since("b", 0, 100).unwrap().len(), 1);
        assert_eq!(s.load_sessions().unwrap().len(), 2);
        // The clear marker continues the existing seq numbering; clients drop earlier events based on it
        s.append_event("a", &Event { seq: 3, ts: 3, body: EventBody::Cleared {} }).unwrap();
        let ev = s.events_since("a", 0, 100).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].seq, 3);
        assert_eq!(serde_json::to_string(&ev[0].body).unwrap(), r#"{"kind":"cleared"}"#);
    }

    #[test]
    fn events_and_sessions() {
        let s = Store::open_memory().unwrap();
        s.save_session(&info("a")).unwrap();
        for i in 1..=5 {
            s.append_event(
                "a",
                &Event {
                    seq: i,
                    ts: i,
                    body: EventBody::UserMessage {
                        text: format!("m{i}"),
                        images: vec![],
                        origin: None,
                    },
                },
            )
            .unwrap();
        }
        assert_eq!(s.max_seq("a").unwrap(), 5);
        assert_eq!(s.count_user_messages("a").unwrap(), 5);
        assert_eq!(s.count_user_messages("b").unwrap(), 0);
        let (tail, more) = s.events_tail("a", None, 2).unwrap();
        assert_eq!(tail.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4, 5]);
        assert!(more);
        let (older, more) = s.events_tail("a", Some(4), 10).unwrap();
        assert_eq!(older.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(!more);
        let ev = s.events_since("a", 3, 100).unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].seq, 4);
        assert_eq!(s.load_sessions().unwrap().len(), 1);
        s.append_event("a", &Event { seq: 6, ts: 6, body: EventBody::AssistantText { id: "x".into(), text: "修复 Nginx 配置 100%".into() } }).unwrap();
        let hits = s.search("nginx", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1, 6);
        assert_eq!(s.search("100%", 10).unwrap().len(), 1);
        assert_eq!(s.search("m3", 10).unwrap().len(), 1);
        assert_eq!(s.search("kind", 10).unwrap().len(), 0);

        // Child sessions (parentId set) are excluded inside SQL before LIMIT so they cannot crowd out top-level hits.
        let mut child = info("child-side");
        child.parent_id = Some("a".into());
        child.side_chat = true;
        s.save_session(&child).unwrap();
        s.append_event(
            "child-side",
            &Event {
                seq: 1,
                ts: 10_000,
                body: EventBody::UserMessage {
                    text: "nginx child noise".into(),
                    images: vec![],
                    origin: None,
                },
            },
        )
        .unwrap();
        let top_only = s.search("nginx", 1).unwrap();
        assert_eq!(top_only.len(), 1);
        assert_eq!(top_only[0].0, "a");

        s.delete_session("child-side").unwrap();
        s.delete_session("a").unwrap();
        assert_eq!(s.max_seq("a").unwrap(), 0);
    }

    #[test]
    fn user_messages_returns_ordered_summaries_and_respects_clear() {
        let s = Store::open_memory().unwrap();
        s.save_session(&info("a")).unwrap();
        s.save_session(&info("b")).unwrap();
        s.append_event(
            "a",
            &Event {
                seq: 1,
                ts: 100,
                body: EventBody::UserMessage {
                    text: "first prompt".into(),
                    images: vec![ImageRef { id: "img-1".into(), mime_type: "image/png".into() }],
                    origin: None,
                },
            },
        )
        .unwrap();
        s.append_event(
            "a",
            &Event {
                seq: 2,
                ts: 110,
                body: EventBody::AssistantText { id: "r1".into(), text: "reply".into() },
            },
        )
        .unwrap();
        s.append_event(
            "a",
            &Event {
                seq: 3,
                ts: 120,
                body: EventBody::ToolCall {
                    id: "t1".into(),
                    name: "Bash".into(),
                    title: "ls".into(),
                    input: serde_json::Value::Null,
                    diffs: vec![],
                },
            },
        )
        .unwrap();
        s.append_event(
            "a",
            &Event {
                seq: 4,
                ts: 130,
                body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
            },
        )
        .unwrap();
        s.append_event(
            "a",
            &Event {
                seq: 5,
                ts: 140,
                body: EventBody::UserMessage {
                    text: "<notice>bot</notice>".into(),
                    images: vec![],
                    origin: Some("bot-engine".into()),
                },
            },
        )
        .unwrap();
        s.append_event(
            "b",
            &Event {
                seq: 1,
                ts: 150,
                body: EventBody::UserMessage { text: "other".into(), images: vec![], origin: None },
            },
        )
        .unwrap();

        let list = s.user_messages("a").unwrap();
        assert_eq!(
            list,
            vec![
                UserMessageSummary {
                    seq: 1,
                    ts: 100,
                    text: "first prompt".into(),
                    images: 1,
                    origin: None,
                },
                UserMessageSummary {
                    seq: 5,
                    ts: 140,
                    text: "<notice>bot</notice>".into(),
                    images: 0,
                    origin: Some("bot-engine".into()),
                },
            ]
        );

        s.delete_events("a").unwrap();
        s.append_event("a", &Event { seq: 6, ts: 200, body: EventBody::Cleared {} }).unwrap();
        s.append_event(
            "a",
            &Event {
                seq: 7,
                ts: 210,
                body: EventBody::UserMessage { text: "after clear".into(), images: vec![], origin: None },
            },
        )
        .unwrap();

        assert_eq!(
            s.user_messages("a").unwrap(),
            vec![UserMessageSummary {
                seq: 7,
                ts: 210,
                text: "after clear".into(),
                images: 0,
                origin: None,
            }]
        );
        assert_eq!(s.user_messages("b").unwrap().len(), 1);
    }

    #[test]
    fn repaired_updated_at_restores_polluted_and_is_idempotent() {
        let s = Store::open_memory().unwrap();
        let switch = EventBody::AccountSwitched {
            from_id: Some("a1".into()),
            from_label: Some("A".into()),
            to_id: "a2".into(),
            to_label: "B".into(),
            reason: "host_active".into(),
            context_carried: "summary_injected".into(),
        };

        // 1) Trailing AccountSwitched after TurnEnd + Status::Exited restores TurnEnd ts
        s.save_session(&info("polluted-turn")).unwrap();
        s.append_event(
            "polluted-turn",
            &Event {
                seq: 1,
                ts: 1000,
                body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
            },
        )
        .unwrap();
        s.append_event(
            "polluted-turn",
            &Event { seq: 2, ts: 2000, body: EventBody::Status { status: SessionStatus::Exited, message: None, detail: None } },
        )
        .unwrap();
        s.append_event("polluted-turn", &Event { seq: 3, ts: 5000, body: switch.clone() }).unwrap();
        assert_eq!(s.repaired_updated_at("polluted-turn", 500, 5000).unwrap(), Some(1000));
        // Idempotent once already repaired
        assert_eq!(s.repaired_updated_at("polluted-turn", 500, 1000).unwrap(), None);

        // 2) Trailing AccountSwitched after Error + Status::Error (matching exit message) restores pre-exit ts
        s.save_session(&info("polluted-err")).unwrap();
        s.append_event(
            "polluted-err",
            &Event { seq: 1, ts: 1200, body: EventBody::AssistantText { id: "m1".into(), text: "hi".into() } },
        )
        .unwrap();
        s.append_event(
            "polluted-err",
            &Event { seq: 2, ts: 1800, body: EventBody::error("boom") },
        )
        .unwrap();
        s.append_event(
            "polluted-err",
            &Event {
                seq: 3,
                ts: 1801,
                body: EventBody::Status { status: SessionStatus::Error, message: Some("boom".into()), detail: None },
            },
        )
        .unwrap();
        s.append_event(
            "polluted-err",
            &Event { seq: 4, ts: 2500, body: EventBody::Interrupted { reason: "restart".into() } },
        )
        .unwrap();
        s.append_event("polluted-err", &Event { seq: 5, ts: 6000, body: switch.clone() }).unwrap();
        assert_eq!(s.repaired_updated_at("polluted-err", 500, 6000).unwrap(), Some(1200));

        // 3) Trailing AccountSwitched with no prior real events falls back to created_at
        s.save_session(&info("polluted-empty")).unwrap();
        s.append_event(
            "polluted-empty",
            &Event { seq: 1, ts: 900, body: EventBody::Status { status: SessionStatus::Exited, message: None, detail: None } },
        )
        .unwrap();
        s.append_event("polluted-empty", &Event { seq: 2, ts: 7000, body: switch.clone() }).unwrap();
        assert_eq!(s.repaired_updated_at("polluted-empty", 400, 7000).unwrap(), Some(400));

        // 4) AccountSwitched in the middle followed by a newer TurnEnd returns None
        s.save_session(&info("mid-switch")).unwrap();
        s.append_event("mid-switch", &Event { seq: 1, ts: 1000, body: switch }).unwrap();
        s.append_event(
            "mid-switch",
            &Event {
                seq: 2,
                ts: 3000,
                body: EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None },
            },
        )
        .unwrap();
        assert_eq!(s.repaired_updated_at("mid-switch", 500, 3000).unwrap(), None);
    }

    #[test]
    fn browser_profiles_crud() {
        let s = Store::open_memory().unwrap();
        assert!(s.list_browser_profiles().unwrap().is_empty());
        let p = BrowserProfile {
            id: "bp-a".into(),
            name: "Account A".into(),
            color: "blue".into(),
            is_default: true,
            created_at: 100,
            updated_at: 100,
        };
        s.save_browser_profile(&p).unwrap();
        assert_eq!(s.get_browser_profile("bp-a").unwrap(), Some(p.clone()));
        assert_eq!(s.default_browser_profile().unwrap().map(|x| x.id), Some("bp-a".into()));
        let p_other = BrowserProfile {
            id: "bp-b".into(),
            name: "Account B".into(),
            color: "green".into(),
            is_default: true,
            created_at: 150,
            updated_at: 150,
        };
        s.save_browser_profile(&p_other).unwrap();
        assert_eq!(s.default_browser_profile().unwrap().map(|x| x.id), Some("bp-b".into()));
        assert!(!s.get_browser_profile("bp-a").unwrap().unwrap().is_default);
        s.delete_browser_profile("bp-b").unwrap();
        assert!(s.default_browser_profile().unwrap().is_none());
        let p2 = BrowserProfile { name: "Staging".into(), color: "orange".into(), is_default: false, updated_at: 200, ..p };
        s.save_browser_profile(&p2).unwrap();
        let list = s.list_browser_profiles().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Staging");
        s.delete_browser_profile("bp-a").unwrap();
        assert!(s.get_browser_profile("bp-a").unwrap().is_none());
    }

    #[test]
    fn browser_bookmarks_crud() {
        let s = Store::open_memory().unwrap();
        assert!(s.list_browser_bookmarks().unwrap().is_empty());
        let folder = BrowserBookmark {
            id: "f-1".into(),
            kind: "folder".into(),
            title: "常用工具".into(),
            url: String::new(),
            parent_id: None,
            position: 0,
            created_at: 100,
            updated_at: 100,
        };
        let child = BrowserBookmark {
            id: "b-1".into(),
            kind: "bookmark".into(),
            title: "Docs".into(),
            url: "https://example.com".into(),
            parent_id: Some("f-1".into()),
            position: 0,
            created_at: 101,
            updated_at: 101,
        };
        let root_bm = BrowserBookmark {
            id: "b-2".into(),
            kind: "bookmark".into(),
            title: "GitHub".into(),
            url: "https://github.com".into(),
            parent_id: None,
            position: 1,
            created_at: 102,
            updated_at: 102,
        };
        s.save_browser_bookmark(&folder).unwrap();
        s.save_browser_bookmark(&child).unwrap();
        s.save_browser_bookmark(&root_bm).unwrap();
        assert_eq!(s.list_browser_bookmarks().unwrap().len(), 3);
        let edited = BrowserBookmark { title: "GitHub Enterprise".into(), updated_at: 200, ..root_bm };
        s.save_browser_bookmark(&edited).unwrap();
        assert_eq!(s.get_browser_bookmark("b-2").unwrap().unwrap().title, "GitHub Enterprise");
        // Deleting a folder removes child bookmarks too
        s.delete_browser_bookmark("f-1").unwrap();
        let left = s.list_browser_bookmarks().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "b-2");
    }

    #[test]
    fn usage_log_migration_backfills_legacy_rows_without_overwriting_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
                 CREATE TABLE usage_log (
                     session_id TEXT NOT NULL,
                     tool TEXT NOT NULL,
                     ts INTEGER NOT NULL,
                     input_tokens INTEGER NOT NULL,
                     output_tokens INTEGER NOT NULL,
                     cache_read_tokens INTEGER NOT NULL,
                     cache_write_tokens INTEGER NOT NULL,
                     cost_usd REAL NOT NULL,
                     credits REAL NOT NULL
                 );",
            )
            .unwrap();
            let mut si = info("s-legacy");
            si.tool = yi_proto::ToolKind::Kiro;
            si.cwd = "/repo/wt".into();
            si.model = Some("model-v1".into());
            si.external_id = Some("ext-legacy".into());
            si.worktree = Some(yi_proto::SessionWorktree {
                repo_root: "/repo/main".into(),
                branch: "feat".into(),
                base_branch: None,
                base_commit: None,
                temporary_branch: false,
                attached: false,
            });
            conn.execute(
                "INSERT INTO sessions(id, info) VALUES (?1, ?2)",
                params![si.id, serde_json::to_string(&si).unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO usage_log(session_id, tool, ts, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd, credits)
                 VALUES (?1, 'kiro', 1000, 0, 0, 0, 0, 0.0, 1.25)",
                params![si.id],
            )
            .unwrap();

            // First open migrates and backfills the legacy row, and logs a new snapshot row before model switches
            let mut updated = si;
            updated.model = Some("model-v2".into());
            let store = Store::open(&db_path).unwrap();
            store
                .log_usage(
                    "s-legacy",
                    "kiro",
                    2000,
                    &Usage { credits: 2.0, ..Default::default() },
                    "/repo/other",
                    "model-snapshot",
                    "ext-snap",
                )
                .unwrap();
            store.save_session(&updated).unwrap();
        }

        // Second open must preserve the explicit snapshot row, then delete_session leaves backfilled legacy metadata intact
        let store = Store::open(&db_path).unwrap();
        store.delete_session("s-legacy").unwrap();
        let rows = store.usage_rows_range(0, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cwd, "/repo/main");
        assert_eq!(rows[0].model, "model-v1");
        assert_eq!(rows[0].external_id, "ext-legacy");
        assert_eq!(rows[1].cwd, "/repo/other");
        assert_eq!(rows[1].model, "model-snapshot");
        assert_eq!(rows[1].external_id, "ext-snap");
    }

    #[test]
    fn history_index_acp_cache_and_batch_events_roundtrip() {
        let s = Store::open_memory().unwrap();
        let row = CachedHistoryRow {
            path: "/tmp/rollout-1.jsonl".into(),
            mtime_ms: 1700000000,
            size: 4096,
            valid: true,
            id: "ext-1".into(),
            cwd: "/repo/a".into(),
            title: "Fix bug".into(),
            updated_at: 1700000123,
            message_count: Some(8),
            readable: true,
        };
        s.upsert_history_index_batch("codex", &[row], &[]).unwrap();
        let loaded = s.load_history_index("codex").unwrap();
        assert_eq!(loaded.len(), 1);
        let got = loaded.get("/tmp/rollout-1.jsonl").unwrap();
        assert_eq!(got.id, "ext-1");
        assert_eq!(got.title, "Fix bug");
        assert_eq!(got.message_count, Some(8));

        s.upsert_history_index_batch("codex", &[], &["/tmp/rollout-1.jsonl".into()])
            .unwrap();
        assert!(s.load_history_index("codex").unwrap().is_empty());

        let entry = HistoryEntry {
            agent: None,
            tool: ToolKind::Antigravity,
            id: "agy-1".into(),
            cwd: "/repo/b".into(),
            title: "Agy chat".into(),
            updated_at: 1700000500,
            message_count: None,
            readable: false,
            imported_session_id: None,
            project_root: None,
            branch: None,
            file_size: None,
            noise: false,
        };
        s.save_history_acp_cache("antigravity", "default", 1700000600, &[entry])
            .unwrap();
        let (ts, entries) = s
            .load_history_acp_cache("antigravity", "default")
            .unwrap()
            .unwrap();
        assert_eq!(ts, 1700000600);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "agy-1");

        s.save_session(&info("batch-1")).unwrap();
        let last_seq = s
            .append_events_batch(
                "batch-1",
                &[
                    EventBody::UserMessage {
                        text: "hello".into(),
                        images: vec![],
                        origin: None,
                    },
                    EventBody::AssistantText {
                        id: "m1".into(),
                        text: "world".into(),
                    },
                ],
                123456,
            )
            .unwrap();
        assert_eq!(last_seq, 2);
        let evs = s.events_since("batch-1", 0, 10).unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].ts, 123456);
        assert_eq!(evs[1].seq, 2);

        let mut atomic_info = info("atomic-1");
        atomic_info.last_seq = 2;
        let atomic_last = s
            .save_session_with_events(
                &atomic_info,
                &[
                    EventBody::UserMessage {
                        text: "q".into(),
                        images: vec![],
                        origin: None,
                    },
                    EventBody::AssistantText {
                        id: "a".into(),
                        text: "r".into(),
                    },
                ],
                999000,
            )
            .unwrap();
        assert_eq!(atomic_last, 2);
        let sessions = s.load_sessions().unwrap();
        assert!(sessions.iter().any(|x| x.id == "atomic-1"));
        let atomic_evs = s.events_since("atomic-1", 0, 10).unwrap();
        assert_eq!(atomic_evs.len(), 2);
        assert_eq!(atomic_evs[0].ts, 999000);
    }

    #[test]
    fn tool_external_cwds_matches_v2_agent_and_legacy_custom_acp_json() {
        let s = Store::open_memory().unwrap();
        // 1. v2 dual-written custom ACP session (`agent: "acp:copilot"`, `tool: "acp"`, `acpAgentId: "copilot"`)
        let mut custom = info("s-custom");
        custom.tool = ToolKind::Acp;
        custom.acp_agent_id = Some("copilot".into());
        custom.external_id = Some("ext-copilot-1".into());
        custom.cwd = "/repo/copilot".into();
        s.save_session(&custom).unwrap();

        // 2. Legacy v1-only JSON blob on disk (no `$.agent` field, only `$.tool` + `$.acpAgentId`)
        let legacy_v1 = serde_json::json!({
            "id": "s-legacy",
            "tool": "acp",
            "acpAgentId": "kimi",
            "mode": "structured",
            "cwd": "/repo/kimi",
            "title": "legacy",
            "status": "idle",
            "externalId": "ext-kimi-1",
            "createdAt": 1,
            "updatedAt": 1,
            "lastSeq": 0,
            "pendingPermissions": 0,
            "usage": {}
        });
        s.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO sessions (id, info) VALUES (?1, ?2)",
                params!["s-legacy", legacy_v1.to_string()],
            )
            .unwrap();

        let copilot_cwds = s.tool_external_cwds("acp:copilot").unwrap();
        assert_eq!(copilot_cwds.get("ext-copilot-1").map(String::as_str), Some("/repo/copilot"));
        let kimi_cwds = s.tool_external_cwds("acp:kimi").unwrap();
        assert_eq!(kimi_cwds.get("ext-kimi-1").map(String::as_str), Some("/repo/kimi"));

        // 3. Verify stored JSON dual-writes `tool` + `acpAgentId` for zero-loss v1 rollback
        let raw: String = s
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT info FROM sessions WHERE id = 's-custom'", [], |r| r.get(0))
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["agent"], "acp:copilot");
        assert_eq!(parsed["tool"], "acp");
        assert_eq!(parsed["acpAgentId"], "copilot");
    }

    #[test]
    fn events_kind_migration_transitional_queries_and_batched_backfill() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-events.db");

        // Build a legacy DB without `events.kind` and populate rows directly.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
                 CREATE TABLE events (
                     session_id TEXT NOT NULL,
                     seq INTEGER NOT NULL,
                     ts INTEGER NOT NULL,
                     body TEXT NOT NULL,
                     PRIMARY KEY (session_id, seq)
                 );",
            )
            .unwrap();
            let si = info("s1");
            conn.execute(
                "INSERT INTO sessions(id, info) VALUES (?1, ?2)",
                params![si.id, serde_json::to_string(&si).unwrap()],
            )
            .unwrap();
            let rows: Vec<(i64, i64, String)> = vec![
                (1, 100, serde_json::json!({"kind": "user_message", "text": "hello needle"}).to_string()),
                (2, 110, serde_json::json!({"kind": "plan", "entries": [{"content": "step1", "status": "pending"}]}).to_string()),
                (3, 120, serde_json::json!({"kind": "assistant_text", "id": "a1", "text": "reply body"}).to_string()),
                (4, 130, serde_json::json!({"kind": "turn_end", "stopReason": "end_turn"}).to_string()),
                // Legacy v1 handoff without `"agent"` field
                (5, 140, serde_json::json!({"kind": "handoff", "sessionId": "s2", "tool": "acp", "acpAgentId": "copilot", "to": true}).to_string()),
                (6, 150, serde_json::json!({"kind": "error", "message": "oops"}).to_string()),
            ];
            for (seq, ts, body) in rows {
                conn.execute(
                    "INSERT INTO events(session_id, seq, ts, body) VALUES ('s1', ?1, ?2, ?3)",
                    params![seq, ts, body],
                )
                .unwrap();
            }
        }

        // Open with Store::open: must NOT block rewriting rows, must flag `needs_kind_backfill() == true`,
        // and all transitional queries must work accurately before backfill completes.
        let store = Store::open(&db_path).unwrap();
        assert!(store.needs_kind_backfill());
        assert_eq!(store.read_pool.len(), READ_POOL_SIZE);

        assert_eq!(store.count_user_messages("s1").unwrap(), 1);
        assert_eq!(store.user_messages("s1").unwrap().len(), 1);
        assert_eq!(store.user_messages("s1").unwrap()[0].text, "hello needle");
        assert!(matches!(store.last_plan("s1").unwrap(), Some(EventBody::Plan { .. })));
        assert_eq!(store.turn_settle_seqs("s1", 0).unwrap(), (Some(1), Some(4), Some(6)));
        assert_eq!(store.latest_assistant_text_after("s1", 0).unwrap().as_deref(), Some("reply body"));
        assert_eq!(store.search("needle", 10).unwrap().len(), 1);
        assert_eq!(
            store.message_counts_by_session(0, None, &["s1".to_string()]).unwrap().get("s1"),
            Some(&2)
        );

        // `events_tail_raw` with `limit == 0` checks existence without fetching rows.
        let (empty_ev, has_more) = store.events_tail_raw("s1", None, 0).unwrap();
        assert!(empty_ev.is_empty());
        assert!(has_more);
        let (empty_other, other_more) = store.events_tail_raw("missing", None, 0).unwrap();
        assert!(empty_other.is_empty());
        assert!(!other_more);

        // `events_tail_raw` and `append_events_tail_json` / `append_events_since_json` preserve exact order
        // and upgrade legacy v1 `handoff` rows to v2 `agent`.
        let (raw_events, more) = store.events_tail_raw("s1", None, 10).unwrap();
        assert!(!more);
        assert_eq!(raw_events.len(), 6);
        let handoff_val: serde_json::Value = serde_json::from_str(raw_events[4].get()).unwrap();
        assert_eq!(handoff_val["seq"], 5);
        assert_eq!(handoff_val["kind"], "handoff");
        assert_eq!(handoff_val["agent"], "acp:copilot");

        let mut tail_json = String::new();
        let (tail_more, tail_max) = store.append_events_tail_json("s1", None, 10, &mut tail_json).unwrap();
        assert!(!tail_more);
        assert_eq!(tail_max, 6);
        let parsed_tail: serde_json::Value = serde_json::from_str(&tail_json).unwrap();
        assert_eq!(parsed_tail.as_array().unwrap().len(), 6);
        assert_eq!(parsed_tail[4]["agent"], "acp:copilot");

        let mut zero_json = String::new();
        let (zero_more, zero_max) = store.append_events_tail_json("s1", None, 0, &mut zero_json).unwrap();
        assert!(zero_more);
        assert_eq!(zero_max, 0);
        assert_eq!(zero_json, "[]");

        let mut since_json = String::new();
        let since_max = store.append_events_since_json("s1", 4, 10, &mut since_json).unwrap();
        assert_eq!(since_max, 6);
        let parsed_since: serde_json::Value = serde_json::from_str(&since_json).unwrap();
        assert_eq!(parsed_since.as_array().unwrap().len(), 2);
        assert_eq!(parsed_since[0]["agent"], "acp:copilot");

        // Run batched backfill in small chunks (batch_size = 2) until complete.
        let mut cursor = None;
        let mut batches = 0;
        while store.backfill_event_kinds_batch(&mut cursor, 2).unwrap() {
            batches += 1;
            assert!(batches < 10, "backfill cursor must make forward progress");
        }
        assert!(!store.needs_kind_backfill());
        assert_eq!(store.meta_get(KIND_BACKFILLED_META_KEY).unwrap().as_deref(), Some("1"));

        // Re-verify all indexed queries after backfill flipped to pure `kind = ...`.
        assert_eq!(store.count_user_messages("s1").unwrap(), 1);
        assert_eq!(store.user_messages("s1").unwrap().len(), 1);
        assert!(matches!(store.last_plan("s1").unwrap(), Some(EventBody::Plan { .. })));
        assert_eq!(store.turn_settle_seqs("s1", 0).unwrap(), (Some(1), Some(4), Some(6)));
        assert_eq!(store.latest_assistant_text_after("s1", 0).unwrap().as_deref(), Some("reply body"));
        assert_eq!(store.search("needle", 10).unwrap().len(), 1);
        assert_eq!(
            store.message_counts_by_session(0, None, &["s1".to_string()]).unwrap().get("s1"),
            Some(&2)
        );

        // Clean handle release on drop + reopen sees `needs_kind_backfill() == false` immediately.
        store.close_readers();
        drop(store);
        let store2 = Store::open(&db_path).unwrap();
        assert!(!store2.needs_kind_backfill());
        store2.close_readers();
        drop(store2);
    }

    #[test]
    fn append_raw_event_json_compacts_multiline_and_skips_corrupt_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("safety.db");
        let store = Store::open(&db_path).unwrap();
        store.save_session(&info("s1")).unwrap();
        {
            let c = store.conn.lock().unwrap();
            // 1. Pretty-printed valid JSON containing raw newlines with populated `kind`.
            c.execute(
                "INSERT INTO events(session_id, seq, ts, kind, body) VALUES(?1, 1, 10, 'user_message', ?2)",
                params!["s1", "{\n  \"kind\": \"user_message\",\n  \"text\": \"pretty\"\n}"],
            )
            .unwrap();
            // 2. Corrupt row with `{...}` framing and `kind = ''` (unbackfilled).
            c.execute(
                "INSERT INTO events(session_id, seq, ts, kind, body) VALUES(?1, 2, 20, '', '{broken}')",
                params!["s1"],
            )
            .unwrap();
            // 3. Corrupt row with `{...}` framing and `kind = 'unknown'` (post-backfill).
            c.execute(
                "INSERT INTO events(session_id, seq, ts, kind, body) VALUES(?1, 3, 30, 'unknown', '{corrupt}')",
                params!["s1"],
            )
            .unwrap();
            // 4. Normal valid single-line row.
            c.execute(
                "INSERT INTO events(session_id, seq, ts, kind, body) VALUES(?1, 4, 40, 'user_message', '{\"kind\":\"user_message\",\"text\":\"ok\"}')",
                params!["s1"],
            )
            .unwrap();
        }

        let mut out = String::new();
        let (more, max_seq) = store.append_events_tail_json("s1", None, 10, &mut out).unwrap();
        assert!(!more);
        assert_eq!(max_seq, 4);
        assert!(!out.contains('\n') && !out.contains('\r'), "wire JSON must stay single-line");
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["seq"], 1);
        assert_eq!(arr[0]["text"], "pretty");
        assert_eq!(arr[1]["seq"], 4);
        assert_eq!(arr[1]["text"], "ok");
    }

    #[test]
    fn read_pool_concurrent_reads_with_writes_and_clean_release() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrent.db");
        let store = std::sync::Arc::new(Store::open(&db_path).unwrap());
        assert_eq!(store.read_pool.len(), READ_POOL_SIZE);
        store.save_session(&info("s1")).unwrap();
        for seq in 1..=20 {
            store
                .append_event(
                    "s1",
                    &Event {
                        seq,
                        ts: seq * 10,
                        body: EventBody::UserMessage {
                            text: format!("msg {seq}"),
                            images: vec![],
                            origin: None,
                        },
                    },
                )
                .unwrap();
        }

        let mut handles = Vec::new();
        for tid in 0..4 {
            let s = store.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..25 {
                    let (evs, _) = s.events_tail_raw("s1", None, 10).unwrap();
                    assert!(evs.len() >= 10);
                    let ums = s.user_messages("s1").unwrap();
                    assert!(ums.len() >= 20);
                    if tid == 0 {
                        let seq = 21 + i;
                        s.append_event(
                            "s1",
                            &Event {
                                seq,
                                ts: seq * 10,
                                body: EventBody::AssistantText {
                                    id: format!("a{seq}"),
                                    text: format!("reply {seq}"),
                                },
                            },
                        )
                        .unwrap();
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(store.max_seq("s1").unwrap(), 45);
        store.close_readers();
        drop(store);
        // Ensure DB file can be removed without sharing violation.
        std::fs::remove_file(&db_path).unwrap();
    }

    #[test]
    fn tool_commands_cache_persists_respects_source_priority_empty_guard_and_delete() {
        let store = Store::open_memory().unwrap();
        let cmd = |name: &str| SlashCommand {
            name: name.into(),
            description: format!("Desc {name}"),
            hint: String::new(),
            kind: None,
            display_name: None,
            scope: None,
        };
        assert!(store.load_tool_commands("acme-agent").unwrap().is_empty());

        // Session fallback writes when empty
        assert!(store
            .save_tool_commands("acme-agent", &[cmd("plan")], CommandCacheSource::Session)
            .unwrap());
        assert_eq!(store.load_tool_commands("acme-agent").unwrap().len(), 1);

        // Empty list never overwrites non-empty cache
        assert!(!store
            .save_tool_commands("acme-agent", &[], CommandCacheSource::Probe)
            .unwrap());
        assert_eq!(store.load_tool_commands("acme-agent").unwrap()[0].name, "plan");

        // Probe upgrades session fallback
        assert!(store
            .save_tool_commands(
                "acme-agent",
                &[cmd("plan"), cmd("context")],
                CommandCacheSource::Probe
            )
            .unwrap());
        assert_eq!(store.load_tool_commands("acme-agent").unwrap().len(), 2);

        // Session fallback must NOT overwrite authoritative probe cache
        assert!(!store
            .save_tool_commands("acme-agent", &[cmd("stale")], CommandCacheSource::Session)
            .unwrap());
        assert_eq!(
            store
                .load_tool_commands("acme-agent")
                .unwrap()
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["plan", "context"]
        );

        // Invalidation clears cache
        store.delete_tool_commands("acme-agent").unwrap();
        assert!(store.load_tool_commands("acme-agent").unwrap().is_empty());
    }

    #[test]
    fn clean_user_message_strips_wrappers_contexts_and_system_origins() {
        // Non-human origins are excluded
        assert!(clean_user_message_for_search("Worker task done", Some("collab")).is_none());
        assert!(clean_user_message_for_search("<event>ping</event>", Some("bot-engine")).is_none());
        // Synthetic /compact and auto-continue prompts are excluded
        assert!(clean_user_message_for_search("  /compact  ", None).is_none());
        assert!(clean_user_message_for_search(
            "Your usage limit has reset. Continue the task you were working on when the limit was reached; do not repeat work that is already complete.",
            None
        )
        .is_none());

        // bot-owner strips leading sync blocks (including connectors / connectors-updated) and keeps real user text
        let owner_msg = "<notes count=\"1\">secret note</notes>\n<memories>mem</memories>\n<connectors>\n[YiConsole: yi_mcp capabilities]\n</connectors>\n<connectors-updated>\n- `ext_mail` (Email): MCP servers: [`email`]\n</connectors-updated>\n<sops>sop-1</sops>\n请帮我排查 nginx 超时";
        let (clean, lower) = clean_user_message_for_search(owner_msg, Some("bot-owner")).unwrap();
        assert_eq!(clean, "请帮我排查 nginx 超时");
        assert_eq!(lower, "请帮我排查 nginx 超时");

        // All <yi-context> and numbered <yi-context-2> blocks (including paste/quote/diff) are stripped,
        // even when body contains a literal `</yi-context>` line.
        let with_ctx = concat!(
            "<yi-session-naming>name it</yi-session-naming>\n",
            "排查线上 502 错误\n\n",
            "<yi-context kind=\"diff\" path=\"src/main.rs\" lines=\"1-5\">\n```diff\n+nginx_diff_noise\n```\n</yi-context>\n\n",
            "<yi-context-2 kind=\"paste\" path=\"pasted\">\nPasted text (20 lines)\nliteral </yi-context> inside\nnginx_paste_noise\n</yi-context-2>\n",
            "<yi-session-naming>trailing</yi-session-naming>"
        );
        let (clean2, _) = clean_user_message_for_search(with_ctx, None).unwrap();
        assert_eq!(clean2, "排查线上 502 错误");

        // Context-only message with no user prose yields None
        let only_ctx = "<yi-context kind=\"quote\" path=\"a.ts\">\nquoted text\n</yi-context>";
        assert!(clean_user_message_for_search(only_ctx, None).is_none());

        // Plain prose mentioning literal `<yi-context>` without attrs/newline stays intact
        let literal = "fix <yi-context parser bug";
        let (clean3, _) = clean_user_message_for_search(literal, None).unwrap();
        assert_eq!(clean3, literal);

        // Collab notify tag without origin is still stripped
        let collab_raw = "<yi-collab-notify runId=\"r1\" taskId=\"t1\">\nWorker task completed\n</yi-collab-notify>";
        assert!(clean_user_message_for_search(collab_raw, None).is_none());
    }

    #[test]
    fn search_user_message_sessions_scopes_unicode_multiterm_and_mutations() {
        let s = Store::open_memory().unwrap();

        let mut host_a = info("host-a");
        host_a.title = "Gateway issue".into();
        let mut host_b = info("host-b");
        host_b.title = "Old gateway".into();
        let mut ws_term = info("ws-term");
        ws_term.workspace_dir = Some("/repo".into());
        let mut side = info("side-1");
        side.parent_id = Some("host-a".into());
        side.side_chat = true;
        let mut bot_main = info("bot-main");
        bot_main.bot = Some(yi_proto::BotLink {
            bot_id: "b1".into(),
            bot_name: "OpsBot".into(),
            role: "bot".into(),
            task_id: None,
            client_id: String::new(),
        });
        let mut bot_task = info("bot-task");
        bot_task.bot = Some(yi_proto::BotLink {
            bot_id: "b1".into(),
            bot_name: "OpsBot".into(),
            role: "task".into(),
            task_id: Some("t1".into()),
            client_id: String::new(),
        });
        for si in [&host_a, &host_b, &ws_term, &side, &bot_main, &bot_task] {
            s.save_session(si).unwrap();
        }

        // host-a: 2 matching messages (seq 1 and seq 3), plus an excluded context-only match (seq 2)
        s.append_event("host-a", &Event { seq: 1, ts: 100, body: EventBody::UserMessage { text: "检查 nginx 超时 Übung".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("host-a", &Event { seq: 2, ts: 200, body: EventBody::UserMessage { text: "unrelated\n<yi-context kind=\"paste\" path=\"p\">\nnginx 超时 Übung\n</yi-context>".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("host-a", &Event { seq: 3, ts: 300, body: EventBody::UserMessage { text: "再次排查 NGINX 超时 übung 情况".into(), images: vec![], origin: None } }).unwrap();
        // host-b: older single match
        s.append_event("host-b", &Event { seq: 1, ts: 150, body: EventBody::UserMessage { text: "nginx 超时 übung".into(), images: vec![], origin: None } }).unwrap();
        // Excluded from host scope (and task/side/workspaceDir excluded from all scope too)
        s.append_event("ws-term", &Event { seq: 1, ts: 500, body: EventBody::UserMessage { text: "nginx 超时 übung".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("side-1", &Event { seq: 1, ts: 500, body: EventBody::UserMessage { text: "nginx 超时 übung".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("bot-main", &Event { seq: 1, ts: 400, body: EventBody::UserMessage { text: "nginx 超时 übung".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("bot-task", &Event { seq: 1, ts: 450, body: EventBody::UserMessage { text: "nginx 超时 übung".into(), images: vec![], origin: None } }).unwrap();

        // Scope::Host returns only host-a (latest seq 3, match_count 2) and host-b (seq 1, match_count 1)
        let host_hits = s.search_user_message_sessions("nginx 超时 ÜBUNG", SearchSessionScope::Host, 10).unwrap();
        assert_eq!(host_hits.len(), 2);
        assert_eq!((host_hits[0].0.as_str(), host_hits[0].1, host_hits[0].4), ("host-a", 3, 2));
        assert_eq!((host_hits[1].0.as_str(), host_hits[1].1, host_hits[1].4), ("host-b", 1, 1));

        // Scope::All includes bot-main (newest ts 400), excludes bot-task, ws-term, side-1
        let all_hits = s.search_user_message_sessions("nginx 超时 übung", SearchSessionScope::All, 10).unwrap();
        let all_ids: Vec<&str> = all_hits.iter().map(|h| h.0.as_str()).collect();
        assert_eq!(all_ids, vec!["bot-main", "host-a", "host-b"]);

        // Rewind truncates seq >= 3 on host-a -> latest becomes seq 1 with match_count 1
        s.truncate_events_from("host-a", 3).unwrap();
        let after_rw = s.search_user_message_sessions("nginx 超时 übung", SearchSessionScope::Host, 10).unwrap();
        assert_eq!((after_rw[0].0.as_str(), after_rw[0].1, after_rw[0].4), ("host-b", 1, 1));
        assert_eq!((after_rw[1].0.as_str(), after_rw[1].1, after_rw[1].4), ("host-a", 1, 1));

        // /clear deletes all indexed messages for host-a
        s.delete_events("host-a").unwrap();
        let after_clear = s.search_user_message_sessions("nginx 超时 übung", SearchSessionScope::Host, 10).unwrap();
        assert_eq!(after_clear.len(), 1);
        assert_eq!(after_clear[0].0, "host-b");

        // delete_session deletes indexed messages for host-b
        s.delete_session("host-b").unwrap();
        assert!(s.search_user_message_sessions("nginx 超时 übung", SearchSessionScope::Host, 10).unwrap().is_empty());

        // save_session_with_events (history import) indexes imported user messages atomically
        let imp = info("imported-1");
        s.save_session_with_events(
            &imp,
            &[
                EventBody::UserMessage { text: "导入的 nginx 代理问题".into(), images: vec![], origin: None },
                EventBody::AssistantText { id: "a1".into(), text: "已处理".into() },
            ],
            600,
        )
        .unwrap();
        let imp_hits = s.search_user_message_sessions("nginx 代理", SearchSessionScope::Host, 10).unwrap();
        assert_eq!(imp_hits.len(), 1);
        assert_eq!((imp_hits[0].0.as_str(), imp_hits[0].1, imp_hits[0].4), ("imported-1", 1, 1));
    }

    #[test]
    fn search_messages_roles_and_two_way_merge_are_consistent() {
        let s = Store::open_memory().unwrap();
        s.save_session(&info("s1")).unwrap();
        // Context-only user noise must NOT appear in User or All search
        s.append_event("s1", &Event { seq: 1, ts: 100, body: EventBody::UserMessage { text: "hi\n<yi-context kind=\"diff\" path=\"a\">\nÜbung_needle\n</yi-context>".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("s1", &Event { seq: 2, ts: 200, body: EventBody::UserMessage { text: "real Übung_needle prompt".into(), images: vec![], origin: None } }).unwrap();
        s.append_event("s1", &Event { seq: 3, ts: 300, body: EventBody::AssistantText { id: "a1".into(), text: "assistant übung_needle reply".into() } }).unwrap();

        let user_only = s.search_messages("übUnG_needle", SearchMessageRole::User, 10).unwrap();
        assert_eq!(user_only.len(), 1);
        assert_eq!(user_only[0].1, 2);

        let assistant_only = s.search_messages("übUnG_needle", SearchMessageRole::Assistant, 10).unwrap();
        assert_eq!(assistant_only.len(), 1);
        assert_eq!(assistant_only[0].1, 3);

        let all = s.search_messages("übUnG_needle", SearchMessageRole::All, 10).unwrap();
        assert_eq!(all.iter().map(|r| r.1).collect::<Vec<_>>(), vec![3, 2]);
    }

    #[test]
    fn user_message_search_backfill_fallback_and_zombie_protection() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-user-search.db");

        // Create a pre-upgrade DB that already completed `events.kind` backfill but has no `user_message_search`.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
                 CREATE TABLE events (
                     session_id TEXT NOT NULL,
                     seq INTEGER NOT NULL,
                     ts INTEGER NOT NULL,
                     kind TEXT NOT NULL DEFAULT '',
                     body TEXT NOT NULL,
                     PRIMARY KEY (session_id, seq)
                 );
                 CREATE TABLE daemon_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO daemon_meta(key, value) VALUES (?1, '1')",
                [KIND_BACKFILLED_META_KEY],
            )
            .unwrap();
            for sid in ["s1", "s2"] {
                let si = info(sid);
                conn.execute(
                    "INSERT INTO sessions(id, info) VALUES (?1, ?2)",
                    params![si.id, serde_json::to_string(&si).unwrap()],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO events(session_id, seq, ts, kind, body) VALUES ('s1', 1, 100, 'user_message', ?1)",
                params![serde_json::json!({"kind": "user_message", "text": "legacy nginx prompt"}).to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events(session_id, seq, ts, kind, body) VALUES ('s2', 1, 200, 'user_message', ?1)",
                params![serde_json::json!({"kind": "user_message", "text": "deleted nginx prompt"}).to_string()],
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        assert!(!store.needs_kind_backfill());
        assert!(store.needs_user_search_backfill());

        // Pre-backfill transitional fallback works immediately
        let pre = store
            .search_user_message_sessions("nginx", SearchSessionScope::Host, 10)
            .unwrap();
        assert_eq!(pre.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), vec!["s2", "s1"]);

        // Delete s2 before backfill runs (and verify backfill does not resurrect it)
        store.delete_session("s2").unwrap();
        let mut cursor = None;
        while store.backfill_user_message_search_batch(&mut cursor, 1).unwrap() {}
        assert!(!store.needs_user_search_backfill());

        let post = store
            .search_user_message_sessions("nginx", SearchSessionScope::Host, 10)
            .unwrap();
        assert_eq!(post.len(), 1);
        assert_eq!(post[0].0, "s1");

        // Reopen confirms backfill flag persists
        store.close_readers();
        drop(store);
        let store2 = Store::open(&db_path).unwrap();
        assert!(!store2.needs_user_search_backfill());
        assert_eq!(
            store2
                .search_user_message_sessions("nginx", SearchSessionScope::Host, 10)
                .unwrap()
                .len(),
            1
        );
        store2.close_readers();
    }

    #[test]
    fn batched_search_paginates_unicode_and_ties_without_loss() {
        let s = Store::open_memory().unwrap();
        for sid in ["s1", "s2", "s3"] {
            s.save_session(&info(sid)).unwrap();
        }
        // Populate assistant replies across sessions with identical timestamps/seqs and non-ASCII cased text
        for (sid, seq, ts, text) in [
            ("s1", 1, 100, "First Übung guide"),
            ("s2", 1, 100, "Second übung guide"),
            ("s3", 1, 100, "Unrelated filler text"),
            ("s1", 2, 200, "No match here"),
            ("s2", 2, 200, "Another ÜBUNG reply"),
            ("s3", 2, 300, "Newest Übung answer"),
        ] {
            s.append_event(
                sid,
                &Event {
                    seq,
                    ts,
                    body: EventBody::AssistantText {
                        id: format!("{sid}-{seq}"),
                        text: text.into(),
                    },
                },
            )
            .unwrap();
        }
        // Force 2-row batches across 6 assistant rows with non-ASCII token `übung`
        let tokens = tokenize_search_query("übung");
        let asst_hits = s
            .search_assistant_messages_leg_batched(&tokens, 3, 2)
            .unwrap();
        assert_eq!(asst_hits.len(), 3);
        assert_eq!(asst_hits[0].0, "s3");
        assert_eq!(asst_hits[0].1, 2);
        assert_eq!(asst_hits[1].0, "s2");
        assert_eq!(asst_hits[1].1, 2);
        // Tie at ts=100, seq=1 breaks deterministically by session_id DESC (`s2` before `s1`)
        assert_eq!(asst_hits[2].0, "s2");
        assert_eq!(asst_hits[2].1, 1);

        let all_asst = s
            .search_assistant_messages_leg_batched(&tokens, 10, 2)
            .unwrap();
        assert_eq!(all_asst.len(), 4);
        assert_eq!(all_asst[3].0, "s1");

        // Now populate user messages including context-only noise that drops entire batches
        for (sid, seq, ts, text) in [
            ("s1", 3, 400, "User Übung question 1"),
            ("s1", 4, 500, "<yi-context kind=\"code\" path=\"a.rs\" lines=\"1-1\">\nÜbung\n</yi-context>\n\nnormal"),
            ("s2", 3, 500, "User übung question 2"),
            ("s2", 4, 600, "User ÜBUNG question 3"),
            ("s3", 3, 700, "<yi-context kind=\"paste\">\nÜbung only in paste\n</yi-context>\n\nhello"),
        ] {
            s.append_event(
                sid,
                &Event {
                    seq,
                    ts,
                    body: EventBody::UserMessage {
                        text: text.into(),
                        images: vec![],
                        origin: None,
                    },
                },
            )
            .unwrap();
        }
        let user_fallback = s
            .search_user_messages_leg_fallback(&tokens, 10, 2)
            .unwrap();
        assert_eq!(
            user_fallback
                .iter()
                .map(|r| (r.0.as_str(), r.1))
                .collect::<Vec<_>>(),
            vec![("s2", 4), ("s2", 3), ("s1", 3)]
        );

        let scope_sql = "(json_extract(s.info, '$.parentId') IS NULL OR json_extract(s.info, '$.parentId') = '')";
        let sess_fallback = s
            .search_user_message_sessions_fallback(&tokens, scope_sql, 10, 2)
            .unwrap();
        assert_eq!(
            sess_fallback
                .iter()
                .map(|r| (r.0.as_str(), r.1, r.4))
                .collect::<Vec<_>>(),
            vec![("s2", 4, 2), ("s1", 3, 1)]
        );
    }

    #[test]
    fn append_event_fast_path_and_overwrite_search_consistency() {
        let s = Store::open_memory().unwrap();
        s.save_session(&info("s1")).unwrap();

        // 1. Fresh user message gets indexed into user_message_search
        s.append_event(
            "s1",
            &Event {
                seq: 1,
                ts: 100,
                body: EventBody::UserMessage {
                    text: "unique_fastpath_needle".into(),
                    images: vec![],
                    origin: None,
                },
            },
        )
        .unwrap();
        // 2. Fresh non-user event takes INSERT OR IGNORE fast path without disturbing seq 1
        s.append_event(
            "s1",
            &Event {
                seq: 2,
                ts: 200,
                body: EventBody::AssistantText {
                    id: "a1".into(),
                    text: "reply".into(),
                },
            },
        )
        .unwrap();
        assert_eq!(s.events_since("s1", 0, 10).unwrap().len(), 2);
        let hits = s
            .search_user_message_sessions("unique_fastpath_needle", SearchSessionScope::Host, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "s1");

        // 3. Overwriting seq 1 with a non-user event must replace the event and purge stale search index row
        s.append_event(
            "s1",
            &Event {
                seq: 1,
                ts: 300,
                body: EventBody::AssistantText {
                    id: "a0".into(),
                    text: "overwritten".into(),
                },
            },
        )
        .unwrap();
        let evs = s.events_since("s1", 0, 10).unwrap();
        assert_eq!(evs.len(), 2);
        assert!(matches!(evs[0].body, EventBody::AssistantText { ref text, .. } if text == "overwritten"));
        let hits_after = s
            .search_user_message_sessions("unique_fastpath_needle", SearchSessionScope::Host, 10)
            .unwrap();
        assert!(
            hits_after.is_empty(),
            "overwriting an indexed user_message seq with a non-user event must clear user_message_search"
        );

        // 4. Overwriting seq 3 (user message) with a non-searchable user message (/compact) also purges it
        s.append_event(
            "s1",
            &Event {
                seq: 3,
                ts: 400,
                body: EventBody::UserMessage {
                    text: "second_overwrite_needle".into(),
                    images: vec![],
                    origin: None,
                },
            },
        )
        .unwrap();
        assert_eq!(
            s.search_user_message_sessions("second_overwrite_needle", SearchSessionScope::Host, 10)
                .unwrap()
                .len(),
            1
        );
        s.append_event(
            "s1",
            &Event {
                seq: 3,
                ts: 500,
                body: EventBody::UserMessage {
                    text: "/compact".into(),
                    images: vec![],
                    origin: None,
                },
            },
        )
        .unwrap();
        assert!(
            s.search_user_message_sessions("second_overwrite_needle", SearchSessionScope::Host, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn usage_worktree_backfill_runs_once_and_skips_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("backfill-once.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, info TEXT NOT NULL);
                 CREATE TABLE usage_log (
                     session_id TEXT NOT NULL,
                     tool TEXT NOT NULL,
                     ts INTEGER NOT NULL,
                     input_tokens INTEGER NOT NULL,
                     output_tokens INTEGER NOT NULL,
                     cache_read_tokens INTEGER NOT NULL,
                     cache_write_tokens INTEGER NOT NULL,
                     cost_usd REAL NOT NULL,
                     credits REAL NOT NULL
                 );",
            )
            .unwrap();
            let mut s1 = info("s-backfill-1");
            s1.cwd = "/repo/wt-1".into();
            s1.model = Some("m1".into());
            s1.external_id = Some("ext-1".into());
            s1.worktree = Some(yi_proto::SessionWorktree {
                repo_root: "/repo/main".into(),
                branch: "feat-1".into(),
                base_branch: None,
                base_commit: None,
                temporary_branch: false,
                attached: false,
            });
            conn.execute(
                "INSERT INTO sessions(id, info) VALUES (?1, ?2)",
                params![s1.id, serde_json::to_string(&s1).unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO usage_log(session_id, tool, ts, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd, credits)
                 VALUES (?1, 'claude', 1000, 10, 20, 0, 0, 0.0, 0.0)",
                params![s1.id],
            )
            .unwrap();
        }

        // First open: runs one-time backfill, sets daemon_meta guard, and creates performance indexes.
        {
            let store = Store::open(&db_path).unwrap();
            assert_eq!(
                store.meta_get(USAGE_WORKTREE_BACKFILLED_META_KEY).unwrap().as_deref(),
                Some("1")
            );
            let rows = store.usage_rows_range(0, None).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].cwd, "/repo/main");
            assert_eq!(rows[0].model, "m1");
            assert_eq!(rows[0].external_id, "ext-1");
            {
                let c = store.conn.lock().unwrap();
                let wt_root: String = c
                    .query_row(
                        "SELECT repo_root FROM worktree_history WHERE worktree_cwd = '/repo/wt-1'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(wt_root, "/repo/main");
                for idx in ["idx_usage_log_session", "idx_user_message_search_ts"] {
                    let exists: i64 = c
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                            [idx],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert_eq!(exists, 1, "expected index {idx} to exist");
                }
            }
            store.close_readers();
        }

        // Insert a raw unbackfilled session + empty usage_log row after the one-time migration completed.
        {
            let conn = Connection::open(&db_path).unwrap();
            let mut s2 = info("s-backfill-2");
            s2.cwd = "/repo/wt-2".into();
            s2.model = Some("m2".into());
            s2.external_id = Some("ext-2".into());
            s2.worktree = Some(yi_proto::SessionWorktree {
                repo_root: "/repo/main2".into(),
                branch: "feat-2".into(),
                base_branch: None,
                base_commit: None,
                temporary_branch: false,
                attached: false,
            });
            conn.execute(
                "INSERT INTO sessions(id, info) VALUES (?1, ?2)",
                params![s2.id, serde_json::to_string(&s2).unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO usage_log(session_id, tool, ts, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd, credits, cwd, model, external_id)
                 VALUES (?1, 'claude', 2000, 5, 5, 0, 0, 0.0, 0.0, '', '', '')",
                params![s2.id],
            )
            .unwrap();
        }

        // Second open: skips the historical backfill while preserving previously backfilled rows.
        let store2 = Store::open(&db_path).unwrap();
        let rows2 = store2.usage_rows_range(0, None).unwrap();
        assert_eq!(rows2.len(), 2);
        let r1 = rows2.iter().find(|r| r.session_id == "s-backfill-1").unwrap();
        assert_eq!((r1.cwd.as_str(), r1.model.as_str(), r1.external_id.as_str()), ("/repo/main", "m1", "ext-1"));
        let r2 = rows2.iter().find(|r| r.session_id == "s-backfill-2").unwrap();
        assert_eq!((r2.cwd.as_str(), r2.model.as_str(), r2.external_id.as_str()), ("/repo/main2", "m2", "ext-2"));
        {
            let c = store2.conn.lock().unwrap();
            let raw1: (String, String, String) = c
                .query_row(
                    "SELECT cwd, model, external_id FROM usage_log WHERE session_id = 's-backfill-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!((raw1.0.as_str(), raw1.1.as_str(), raw1.2.as_str()), ("/repo/main", "m1", "ext-1"));
            let raw2: (String, String, String) = c
                .query_row(
                    "SELECT cwd, model, external_id FROM usage_log WHERE session_id = 's-backfill-2'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                (raw2.0.as_str(), raw2.1.as_str(), raw2.2.as_str()),
                ("", "", ""),
                "usage_log backfill UPDATE must be skipped after migration flag is set"
            );
            let wt1: Option<String> = c
                .query_row(
                    "SELECT repo_root FROM worktree_history WHERE worktree_cwd = '/repo/wt-1'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(wt1.as_deref(), Some("/repo/main"));
            let wt2: Option<String> = c
                .query_row(
                    "SELECT repo_root FROM worktree_history WHERE worktree_cwd = '/repo/wt-2'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(wt2, None, "worktree_history backfill must be skipped after migration flag is set");
        }
        store2.close_readers();
    }

    #[test]
    fn max_seqs_by_session_returns_batch_max_per_session() {
        let s = Store::open_memory().unwrap();
        assert!(s.max_seqs_by_session().unwrap().is_empty());

        for sid in ["s1", "s2", "s3"] {
            s.save_session(&info(sid)).unwrap();
        }
        for seq in [1, 2, 5] {
            s.append_event(
                "s1",
                &Event {
                    seq,
                    ts: 100 + seq,
                    body: EventBody::UserMessage {
                        text: format!("m{seq}"),
                        images: vec![],
                        origin: None,
                    },
                },
            )
            .unwrap();
        }
        s.append_event(
            "s2",
            &Event {
                seq: 9,
                ts: 200,
                body: EventBody::UserMessage {
                    text: "m9".into(),
                    images: vec![],
                    origin: None,
                },
            },
        )
        .unwrap();

        let map = s.max_seqs_by_session().unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("s1").copied(), Some(5));
        assert_eq!(map.get("s2").copied(), Some(9));
        assert_eq!(map.get("s3"), None);

        s.truncate_events_from("s1", 3).unwrap();
        s.delete_events("s2").unwrap();
        let map2 = s.max_seqs_by_session().unwrap();
        assert_eq!(map2.len(), 1);
        assert_eq!(map2.get("s1").copied(), Some(2));
        assert_eq!(map2.get("s2"), None);
    }
}
