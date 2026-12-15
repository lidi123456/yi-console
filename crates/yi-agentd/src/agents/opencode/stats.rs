//! OpenCode local SQLite usage collector (`opencode.db`).

use crate::stats::{
    normalize_cwd, resolve_project_cwd, u, usage_tokens, LocalUsageBatch, LocalUsageContext, Rec,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use yi_proto::Usage;

/// Read OpenCode assistant request usage directly from its local SQLite database (`opencode.db`),
/// supporting both v2 (`session_v2`/`session_message`) and v1 (`session`/`message`) schemas.
fn read_db_usage(
    db_path: &Path,
    since_ms: i64,
    until_ms: Option<i64>,
    wt_map: &HashMap<String, String>,
) -> Option<Vec<(Rec, String, String)>> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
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

/// Collector for OpenCode SQLite usage history.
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
    fn opencode_v2_sqlite_usage_aggregates_without_double_counting() {
        let root = std::env::temp_dir().join(format!("yi-oc-stats-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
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
        let q = UsageQuery {
            all: true,
            ..Default::default()
        };
        let v = usage_from_batches(&store, &q, ts + 60_000, |ctx| {
            collect_usage(Some(&db), ctx)
                .map(|b| vec![("opencode".to_string(), b)])
                .unwrap_or_default()
        })
        .unwrap();
        assert_eq!(v["totals"]["opencode"]["inputTokens"].as_u64(), Some(300));
        assert_eq!(v["totals"]["opencode"]["outputTokens"].as_u64(), Some(50));
        assert_eq!(v["totals"]["opencode"]["cacheReadTokens"].as_u64(), Some(100));
        assert_eq!(v["totals"]["opencode"]["cacheWriteTokens"].as_u64(), Some(5));
        assert!((v["totals"]["opencode"]["costUsd"].as_f64().unwrap() - 0.02).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&root);
    }
}
