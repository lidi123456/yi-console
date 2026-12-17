//! Goose local SQLite usage collector (`sessions.db`: `usage_ledger` + `sessions` fallback).

use crate::stats::{
    normalize_cwd, resolve_project_cwd, usage_tokens, LocalUsageBatch, LocalUsageContext, Rec,
};
use crate::util::parse_iso;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use yi_proto::Usage;

fn open_db_ro(db_path: &Path) -> Option<rusqlite::Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = rusqlite::Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(Duration::from_millis(500));
    Some(con)
}

fn has_table_checked(con: &rusqlite::Connection, name: &str) -> Option<bool> {
    match con.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [name],
        |_| Ok(true),
    ) {
        Ok(b) => Some(b),
        Err(rusqlite::Error::QueryReturnedNoRows) => Some(false),
        Err(_) => None,
    }
}

fn has_table(con: &rusqlite::Connection, name: &str) -> bool {
    has_table_checked(con, name).unwrap_or(false)
}

fn normalize_sqlite_ts_str(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    // Convert trailing " UTC" (case-insensitive) to "Z" using byte slice so non-ASCII
    // UTF-8 strings never panic on char boundaries.
    if s.len() > 4 && s.as_bytes()[s.len() - 4..].eq_ignore_ascii_case(b" utc") {
        s.truncate(s.len() - 4);
        s.push('Z');
    }
    // Collapse space before timezone offset: " +08:00" -> "+08:00", " -0530" -> "-0530".
    if let Some(pos) = s.rfind(" +").or_else(|| s.rfind(" -")) {
        if pos >= 10 {
            s.remove(pos);
        }
    }
    // Replace SQLite date/time separating space with 'T'.
    if s.len() >= 11 && s.as_bytes()[10] == b' ' {
        s.replace_range(10..11, "T");
    }
    // Expand compact +/-HHMM offset (e.g. "+0530" -> "+05:30") at end of string.
    if s.len() >= 16 {
        let b = s.as_bytes();
        let n = b.len();
        if matches!(b[n - 5], b'+' | b'-') && b[n - 4..n].iter().all(u8::is_ascii_digit) {
            s.insert(n - 2, ':');
        }
    }
    let has_tz = s.ends_with(['Z', 'z'])
        || s.as_bytes()
            .get(11..)
            .is_some_and(|t| t.contains(&b'+') || t.contains(&b'-'));
    if !has_tz {
        s.push('Z');
    }
    s
}

pub(crate) fn parse_sqlite_ts_ms(val: &rusqlite::types::ValueRef<'_>) -> Option<i64> {
    match val {
        rusqlite::types::ValueRef::Integer(n) => {
            if *n <= 0 {
                None
            } else if *n < 10_000_000_000 {
                Some(*n * 1000)
            } else {
                Some(*n)
            }
        }
        rusqlite::types::ValueRef::Real(f) if f.is_finite() && *f > 0.0 => {
            let n = *f as i64;
            Some(if n < 10_000_000_000 { n * 1000 } else { n })
        }
        rusqlite::types::ValueRef::Text(bytes) => {
            let s = std::str::from_utf8(bytes).ok()?.trim();
            if let Ok(n) = s.parse::<i64>() {
                return if n <= 0 {
                    None
                } else if n < 10_000_000_000 {
                    Some(n * 1000)
                } else {
                    Some(n)
                };
            }
            // Always normalize first: `parse_iso` ignores spaced offsets (`" +08:00"`) and
            // compact offsets (`"+0530"`) instead of returning `None`.
            parse_iso(&normalize_sqlite_ts_str(s))
        }
        _ => None,
    }
}

fn read_db_usage(
    db_path: &Path,
    since_ms: i64,
    until_ms: Option<i64>,
    wt_map: &HashMap<String, String>,
) -> Option<Vec<(Rec, String, String)>> {
    let con = open_db_ro(db_path)?;
    let has_ledger = has_table(&con, "usage_ledger");
    let has_sessions = has_table(&con, "sessions");
    if !has_ledger && !has_sessions {
        return None;
    }

    let until = until_ms.unwrap_or(i64::MAX);
    let mut items = Vec::new();
    let mut covered_sessions = std::collections::HashSet::new();
    let sess_cols = if has_sessions {
        super::history::table_columns(&con, "sessions")
    } else {
        std::collections::HashSet::new()
    };

    // Primary source: Goose 1.63+ `usage_ledger` table has exact per-request tokens and USD cost.
    if has_ledger {
        let lcols = super::history::table_columns(&con, "usage_ledger");
        if lcols.contains("id") && lcols.contains("session_id") && lcols.contains("created_timestamp")
        {
            let model_expr = if lcols.contains("model") {
                "COALESCE(u.model, '')"
            } else {
                "''"
            };
            let inp_expr = if lcols.contains("input_tokens") {
                "COALESCE(u.input_tokens, 0)"
            } else {
                "0"
            };
            let out_expr = if lcols.contains("output_tokens") {
                "COALESCE(u.output_tokens, 0)"
            } else {
                "0"
            };
            let cr_expr = if lcols.contains("cache_read_tokens") {
                "COALESCE(u.cache_read_tokens, 0)"
            } else {
                "0"
            };
            let cw_expr = if lcols.contains("cache_write_tokens") {
                "COALESCE(u.cache_write_tokens, 0)"
            } else {
                "0"
            };
            let cost_expr = if lcols.contains("cost") {
                "COALESCE(u.cost, 0.0)"
            } else {
                "0.0"
            };
            let comp_expr = if lcols.contains("is_compaction") {
                "COALESCE(u.is_compaction, 0)"
            } else {
                "0"
            };
            let (cwd_expr, join_clause) = if has_sessions && sess_cols.contains("working_dir") {
                ("COALESCE(s.working_dir, '')", " LEFT JOIN sessions s ON s.id = u.session_id")
            } else {
                ("''", "")
            };
            let sql = format!(
                "SELECT u.id, u.session_id, u.created_timestamp, {model_expr}, {inp_expr}, {out_expr}, {cr_expr}, {cw_expr}, {cost_expr}, {cwd_expr}, {comp_expr} FROM usage_ledger u{join_clause}"
            );
            if let Ok(mut stmt) = con.prepare(&sql) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    let ts = parse_sqlite_ts_ms(&r.get_ref(2)?).unwrap_or(0);
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        ts,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, f64>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, i64>(10)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        let (id, sid, ts, model, inp, out, cr, cw, cost, cwd, is_compaction) = row;
                        covered_sessions.insert(sid.clone());
                        if ts <= 0 || ts < since_ms || ts >= until {
                            continue;
                        }
                        let usage = Usage {
                            input_tokens: inp.max(0) as u64,
                            output_tokens: out.max(0) as u64,
                            cache_read_tokens: cr.max(0) as u64,
                            cache_write_tokens: cw.max(0) as u64,
                            cost_usd: if cost.is_finite() && cost > 0.0 {
                                cost
                            } else {
                                0.0
                            },
                            credits: 0.0,
                        };
                        if usage_tokens(&usage) == 0 && usage.cost_usd == 0.0 {
                            continue;
                        }
                        let proj_cwd = resolve_project_cwd(&normalize_cwd(&cwd), wt_map);
                        items.push((
                            Rec {
                                ts,
                                model,
                                usage,
                                key: Some(format!("gs:ledger:{id}")),
                                is_message: is_compaction == 0,
                            },
                            proj_cwd,
                            sid,
                        ));
                    }
                }
            }
        }
    }

    // Fallback for older Goose DBs or sessions without ledger entries: `sessions` columns probed via PRAGMA.
    if has_sessions && sess_cols.contains("id") {
        let coalesce_i = |primary: &str, secondary: &str| -> String {
            match (sess_cols.contains(primary), sess_cols.contains(secondary)) {
                (true, true) => format!("COALESCE({primary}, {secondary}, 0)"),
                (true, false) => format!("COALESCE({primary}, 0)"),
                (false, true) => format!("COALESCE({secondary}, 0)"),
                (false, false) => "0".to_string(),
            }
        };
        let cwd_expr = if sess_cols.contains("working_dir") {
            "COALESCE(working_dir, '')"
        } else {
            "''"
        };
        let ts_expr = if sess_cols.contains("updated_at") {
            "updated_at"
        } else if sess_cols.contains("created_at") {
            "created_at"
        } else {
            "0"
        };
        let prov_expr = if sess_cols.contains("provider_name") {
            "COALESCE(provider_name, '')"
        } else {
            "''"
        };
        let model_expr = if sess_cols.contains("model_config_json") {
            "COALESCE(model_config_json, '')"
        } else {
            "''"
        };
        let inp_expr = coalesce_i("accumulated_input_tokens", "input_tokens");
        let out_expr = coalesce_i("accumulated_output_tokens", "output_tokens");
        let cr_expr = coalesce_i("accumulated_cache_read_tokens", "cache_read_tokens");
        let cw_expr = coalesce_i("accumulated_cache_write_tokens", "cache_write_tokens");
        let cost_expr = if sess_cols.contains("accumulated_cost") {
            "COALESCE(accumulated_cost, 0.0)"
        } else {
            "0.0"
        };
        let sql = format!(
            "SELECT id, {cwd_expr}, {ts_expr}, {prov_expr}, {model_expr}, \
             {inp_expr}, {out_expr}, {cr_expr}, {cw_expr}, {cost_expr} FROM sessions"
        );
        if let Ok(mut stmt) = con.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                let ts = parse_sqlite_ts_ms(&r.get_ref(2)?).unwrap_or(0);
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    ts,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, f64>(9)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (sid, cwd, ts, provider, model_json, inp, out, cr, cw, cost) = row;
                    if covered_sessions.contains(&sid) || ts <= 0 || ts < since_ms || ts >= until {
                        continue;
                    }
                    let usage = Usage {
                        input_tokens: inp.max(0) as u64,
                        output_tokens: out.max(0) as u64,
                        cache_read_tokens: cr.max(0) as u64,
                        cache_write_tokens: cw.max(0) as u64,
                        cost_usd: if cost.is_finite() && cost > 0.0 {
                            cost
                        } else {
                            0.0
                        },
                        credits: 0.0,
                    };
                    if usage_tokens(&usage) == 0 && usage.cost_usd == 0.0 {
                        continue;
                    }
                    let model_name = serde_json::from_str::<serde_json::Value>(&model_json)
                        .ok()
                        .and_then(|v| v["model_name"].as_str().map(str::to_string))
                        .unwrap_or_default();
                    let model = match (provider.is_empty(), model_name.is_empty()) {
                        (false, false) => format!("{provider}/{model_name}"),
                        (true, false) => model_name,
                        (false, true) => provider,
                        (true, true) => String::new(),
                    };
                    let proj_cwd = resolve_project_cwd(&normalize_cwd(&cwd), wt_map);
                    items.push((
                        Rec {
                            ts,
                            model,
                            usage,
                            key: Some(format!("gs:sess:{sid}")),
                            is_message: true,
                        },
                        proj_cwd,
                        sid,
                    ));
                }
            }
        }
    }

    if items.is_empty() {
        return None;
    }
    Some(items)
}

/// Snapshot of per-ledger-entry (or `sessions` fallback) usage for a single Goose session.
/// Returns `None` when the DB cannot be opened/queried (e.g. transient `SQLITE_BUSY` lock) so
/// callers do not falsely mark `usage_seeded = true` with an empty snapshot.
pub(crate) fn session_usage_from_db(db_path: &Path, sid: &str) -> Option<HashMap<String, Usage>> {
    let con = open_db_ro(db_path)?;
    let mut out = HashMap::new();
    let has_ledger = has_table_checked(&con, "usage_ledger")?;
    if has_ledger {
        let lcols = super::history::table_columns_checked(&con, "usage_ledger")?;
        if lcols.contains("id") && lcols.contains("session_id") {
            let inp_expr = if lcols.contains("input_tokens") {
                "COALESCE(input_tokens, 0)"
            } else {
                "0"
            };
            let out_expr = if lcols.contains("output_tokens") {
                "COALESCE(output_tokens, 0)"
            } else {
                "0"
            };
            let cr_expr = if lcols.contains("cache_read_tokens") {
                "COALESCE(cache_read_tokens, 0)"
            } else {
                "0"
            };
            let cw_expr = if lcols.contains("cache_write_tokens") {
                "COALESCE(cache_write_tokens, 0)"
            } else {
                "0"
            };
            let cost_expr = if lcols.contains("cost") {
                "COALESCE(cost, 0.0)"
            } else {
                "0.0"
            };
            let sql = format!(
                "SELECT id, {inp_expr}, {out_expr}, {cr_expr}, {cw_expr}, {cost_expr} \
                 FROM usage_ledger WHERE session_id = ?1"
            );
            let mut stmt = con.prepare(&sql).ok()?;
            let rows = stmt
                .query_map([sid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, f64>(5)?,
                    ))
                })
                .ok()?;
            for row in rows {
                let (id, inp, out_t, cr, cw, cost) = row.ok()?;
                out.insert(
                    format!("gs:ledger:{id}"),
                    Usage {
                        input_tokens: inp.max(0) as u64,
                        output_tokens: out_t.max(0) as u64,
                        cache_read_tokens: cr.max(0) as u64,
                        cache_write_tokens: cw.max(0) as u64,
                        cost_usd: if cost.is_finite() && cost > 0.0 {
                            cost
                        } else {
                            0.0
                        },
                        credits: 0.0,
                    },
                );
            }
        }
    }
    if out.is_empty() && has_table_checked(&con, "sessions")? {
        let sess_cols = super::history::table_columns_checked(&con, "sessions")?;
        if sess_cols.contains("id") {
            let coalesce_i = |primary: &str, secondary: &str| -> String {
                match (sess_cols.contains(primary), sess_cols.contains(secondary)) {
                    (true, true) => format!("COALESCE({primary}, {secondary}, 0)"),
                    (true, false) => format!("COALESCE({primary}, 0)"),
                    (false, true) => format!("COALESCE({secondary}, 0)"),
                    (false, false) => "0".to_string(),
                }
            };
            let inp_expr = coalesce_i("accumulated_input_tokens", "input_tokens");
            let out_expr = coalesce_i("accumulated_output_tokens", "output_tokens");
            let cr_expr = coalesce_i("accumulated_cache_read_tokens", "cache_read_tokens");
            let cw_expr = coalesce_i("accumulated_cache_write_tokens", "cache_write_tokens");
            let cost_expr = if sess_cols.contains("accumulated_cost") {
                "COALESCE(accumulated_cost, 0.0)"
            } else {
                "0.0"
            };
            let sql = format!(
                "SELECT {inp_expr}, {out_expr}, {cr_expr}, {cw_expr}, {cost_expr} \
                 FROM sessions WHERE id = ?1"
            );
            let mut stmt = con.prepare(&sql).ok()?;
            let rows = stmt
                .query_map([sid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, f64>(4)?,
                    ))
                })
                .ok()?;
            for row in rows {
                let (inp, out_t, cr, cw, cost) = row.ok()?;
                let usage = Usage {
                    input_tokens: inp.max(0) as u64,
                    output_tokens: out_t.max(0) as u64,
                    cache_read_tokens: cr.max(0) as u64,
                    cache_write_tokens: cw.max(0) as u64,
                    cost_usd: if cost.is_finite() && cost > 0.0 {
                        cost
                    } else {
                        0.0
                    },
                    credits: 0.0,
                };
                if usage_tokens(&usage) > 0 || usage.cost_usd > 0.0 {
                    out.insert(format!("gs:sess:{sid}"), usage);
                }
            }
        }
    }
    Some(out)
}

pub(crate) fn collect_usage(
    db_path: Option<&Path>,
    ctx: &LocalUsageContext<'_>,
) -> Option<LocalUsageBatch> {
    let db = db_path.filter(|p| p.is_file())?;
    let items = read_db_usage(db, ctx.since_ms, ctx.until_ms, ctx.wt_map)?;
    Some(LocalUsageBatch {
        items,
        partial_first_ts: HashMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{usage_from_batches, UsageQuery};
    use crate::store::Store;

    #[test]
    fn goose_usage_ledger_and_fallback_aggregate_tokens_and_cost() {
        let root = std::env::temp_dir().join(format!("yi-goose-stats-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("sessions.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        let ts_sec = 1796973380i64;
        con.execute_batch(&format!(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                working_dir TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                provider_name TEXT,
                model_config_json TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                cache_read_tokens INTEGER,
                cache_write_tokens INTEGER,
                accumulated_input_tokens INTEGER,
                accumulated_output_tokens INTEGER,
                accumulated_cache_read_tokens INTEGER,
                accumulated_cache_write_tokens INTEGER,
                accumulated_cost REAL
            );
            CREATE TABLE usage_ledger (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                created_timestamp INTEGER NOT NULL,
                model TEXT,
                input_tokens INTEGER,
                output_tokens INTEGER,
                total_tokens INTEGER,
                cache_read_tokens INTEGER,
                cache_write_tokens INTEGER,
                cost REAL,
                cost_source TEXT,
                is_compaction INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO sessions VALUES ('s1', '/repo/g', '{ts_sec}', 'openai', '{{"model_name":"gpt-4o"}}', 0,0,0,0, 400, 100, 50, 10, 0.05);
            INSERT INTO usage_ledger (session_id, created_timestamp, model, input_tokens, output_tokens, total_tokens, cache_read_tokens, cache_write_tokens, cost)
            VALUES ('s1', {ts_sec}, 'gpt-4o', 250, 60, 310, 40, 5, 0.03);
            INSERT INTO sessions VALUES ('s2', '/repo/g', '{ts_sec}', 'anthropic', '{{"model_name":"claude-sonnet-4"}}', 0,0,0,0, 150, 40, 20, 0, 0.02);
            "#
        ))
        .unwrap();
        drop(con);

        let store = Store::open_memory().unwrap();
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let v = usage_from_batches(&store, &q, ts_sec * 1000 + 60_000, |ctx| {
            collect_usage(Some(&db), ctx)
                .map(|b| vec![("goose".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();

        // s1 comes from usage_ledger (250/60/40/5, $0.03), s2 falls back to sessions (150/40/20/0, $0.02).
        let tot = &v["totals"]["goose"];
        assert_eq!(tot["inputTokens"].as_u64(), Some(400));
        assert_eq!(tot["outputTokens"].as_u64(), Some(100));
        assert_eq!(tot["cacheReadTokens"].as_u64(), Some(60));
        assert_eq!(tot["cacheWriteTokens"].as_u64(), Some(5));
        assert!((tot["costUsd"].as_f64().unwrap() - 0.05).abs() < 1e-6);

        let live = session_usage_from_db(&db, "s1").unwrap();
        assert_eq!(live.len(), 1);
        let live_fallback = session_usage_from_db(&db, "s2").unwrap();
        assert_eq!(live_fallback.len(), 1);
        assert_eq!(live_fallback["gs:sess:s2"].input_tokens, 150);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_spaced_and_compact_sqlite_timezone_offsets() {
        let spaced = rusqlite::types::ValueRef::Text(b"2026-11-10 10:00:00 +08:00");
        let utc_equiv = rusqlite::types::ValueRef::Text(b"2026-11-10T02:00:00Z");
        assert_eq!(parse_sqlite_ts_ms(&spaced), parse_sqlite_ts_ms(&utc_equiv));

        let compact = rusqlite::types::ValueRef::Text(b"2026-11-10 10:00:00 +0530");
        let compact_utc = rusqlite::types::ValueRef::Text(b"2026-11-10T04:30:00Z");
        assert_eq!(parse_sqlite_ts_ms(&compact), parse_sqlite_ts_ms(&compact_utc));

        let with_utc = rusqlite::types::ValueRef::Text(b"2026-11-10 10:00:00 UTC");
        let iso_utc = rusqlite::types::ValueRef::Text(b"2026-11-10T10:00:00Z");
        assert_eq!(parse_sqlite_ts_ms(&with_utc), parse_sqlite_ts_ms(&iso_utc));

        // Non-ASCII multi-byte UTF-8 input must never panic on char boundaries.
        let multibyte = rusqlite::types::ValueRef::Text("2026-11-10\u{2014}\u{2603}".as_bytes());
        assert_eq!(parse_sqlite_ts_ms(&multibyte), None);
    }

    #[test]
    fn legacy_sessions_schema_works_and_empty_db_returns_none() {
        let root = std::env::temp_dir().join(format!("yi-goose-legacy-st-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("sessions.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        let ts_sec = 1796973380i64;
        con.execute_batch(&format!(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                working_dir TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                input_tokens INTEGER,
                output_tokens INTEGER
            );
            INSERT INTO sessions VALUES ('legacy-1', '/repo/old', '{ts_sec}', 300, 75);
            "#
        ))
        .unwrap();
        drop(con);

        let wt = HashMap::new();
        let rows = read_db_usage(&db, 0, None, &wt).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0.usage.input_tokens, 300);
        assert_eq!(rows[0].0.usage.output_tokens, 75);

        // Empty DB with no usage records returns None so daemon usage_log fallback remains active.
        let empty_db = root.join("empty.db");
        let con2 = rusqlite::Connection::open(&empty_db).unwrap();
        con2.execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY, updated_at TEXT);")
            .unwrap();
        drop(con2);
        assert!(read_db_usage(&empty_db, 0, None, &wt).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
