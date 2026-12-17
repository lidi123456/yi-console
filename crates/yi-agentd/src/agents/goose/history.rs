//! Goose read-only SQLite (`sessions.db`) history listing, offline reading, and model inventory.

use super::stats::parse_sqlite_ts_ms;
use crate::history::session_not_found;
use crate::util::truncate;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use yi_proto::*;

pub(crate) fn goose_data_dir() -> PathBuf {
    if let Some(root) = crate::tools::host_env_var("GOOSE_PATH_ROOT") {
        if !root.trim().is_empty() {
            return crate::paths::expand(&root).join("data");
        }
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = crate::tools::host_env_var("APPDATA") {
            if !appdata.trim().is_empty() {
                return PathBuf::from(appdata).join("Block").join("goose").join("data");
            }
        }
        return crate::paths::home()
            .join("AppData")
            .join("Roaming")
            .join("Block")
            .join("goose")
            .join("data");
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = crate::tools::host_env_var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("goose");
            }
        }
        let xdg_default = crate::paths::home().join(".local").join("share").join("goose");
        if xdg_default.exists() {
            return xdg_default;
        }
        #[cfg(target_os = "macos")]
        {
            let mac = crate::paths::home()
                .join("Library")
                .join("Application Support")
                .join("Block")
                .join("goose")
                .join("data");
            if mac.exists() {
                return mac;
            }
        }
        xdg_default
    }
}

pub(crate) fn goose_db_path() -> PathBuf {
    goose_data_dir().join("sessions").join("sessions.db")
}

fn open_db_ro(db_path: &Path) -> Option<rusqlite::Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = rusqlite::Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(Duration::from_millis(500));
    Some(con)
}

fn has_table(con: &rusqlite::Connection, name: &str) -> bool {
    con.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [name],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

pub(crate) fn table_columns_checked(
    con: &rusqlite::Connection,
    table: &str,
) -> Option<std::collections::HashSet<String>> {
    if table.is_empty() || !table.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Some(std::collections::HashSet::new());
    }
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = con.prepare(&pragma).ok()?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1)).ok()?;
    let mut cols = std::collections::HashSet::new();
    for row in rows {
        cols.insert(row.ok()?);
    }
    Some(cols)
}

pub(crate) fn table_columns(
    con: &rusqlite::Connection,
    table: &str,
) -> std::collections::HashSet<String> {
    table_columns_checked(con, table).unwrap_or_default()
}

fn session_exists_in(con: &rusqlite::Connection, external_id: &str) -> bool {
    con.query_row(
        "SELECT 1 FROM sessions WHERE id = ?1 LIMIT 1",
        [external_id],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

pub(crate) fn session_exists(db_path: &Path, external_id: &str) -> bool {
    if external_id.is_empty() {
        return false;
    }
    let Some(con) = open_db_ro(db_path) else {
        return false;
    };
    if !has_table(&con, "sessions") {
        return false;
    }
    session_exists_in(&con, external_id)
}

pub(crate) fn list_goose_db(db_path: &Path, since_ms: Option<i64>) -> Vec<HistoryEntry> {
    let Some(con) = open_db_ro(db_path) else {
        return vec![];
    };
    if !has_table(&con, "sessions") {
        return vec![];
    }
    let cols = table_columns(&con, "sessions");
    if !cols.contains("id") {
        return vec![];
    }
    let cwd_expr = if cols.contains("working_dir") {
        "COALESCE(s.working_dir, '')"
    } else {
        "''"
    };
    let title_expr = match (cols.contains("name"), cols.contains("description")) {
        (true, true) => "COALESCE(NULLIF(s.name, ''), s.description, '')",
        (true, false) => "COALESCE(s.name, '')",
        (false, true) => "COALESCE(s.description, '')",
        (false, false) => "''",
    };
    let ts_expr = if cols.contains("updated_at") {
        "s.updated_at"
    } else if cols.contains("created_at") {
        "s.created_at"
    } else {
        "0"
    };
    let count_expr = if has_table(&con, "messages") {
        "(SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)"
    } else {
        "0"
    };
    let mut filters = Vec::new();
    if cols.contains("session_type") {
        filters.push("COALESCE(s.session_type, 'user') != 'hidden'");
    }
    if cols.contains("archived_at") {
        filters.push("s.archived_at IS NULL");
    }
    let where_clause = if filters.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", filters.join(" AND "))
    };
    let order_clause = if cols.contains("updated_at") {
        " ORDER BY s.updated_at DESC"
    } else if cols.contains("created_at") {
        " ORDER BY s.created_at DESC"
    } else {
        ""
    };
    let sql = format!(
        "SELECT s.id, {cwd_expr}, {title_expr}, {ts_expr}, {count_expr} FROM sessions s{where_clause}{order_clause}"
    );
    let since = since_ms.unwrap_or(0);
    let mut out = Vec::new();
    let Ok(mut stmt) = con.prepare(&sql) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        let updated_at = parse_sqlite_ts_ms(&r.get_ref(3)?).unwrap_or(0);
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            updated_at,
            r.get::<_, i64>(4)?,
        ))
    }) else {
        return out;
    };

    let agent = AgentId::builtin(super::ID);
    let tool = agent.legacy_tool_fallback();
    for (id, cwd, title, updated_at, mcnt) in rows.flatten() {
        if updated_at > 0 && updated_at < since {
            continue;
        }
        let msg_count = mcnt.max(0) as u64;
        out.push(HistoryEntry {
            agent: Some(agent.clone()),
            tool,
            id,
            cwd,
            title: truncate(&title, 100),
            updated_at,
            message_count: Some(msg_count),
            readable: true,
            imported_session_id: None,
            project_root: None,
            branch: None,
            file_size: None,
            noise: msg_count == 0,
        });
    }
    out
}

fn push_goose_content(role: &str, content: &Value, evs: &mut Vec<EventBody>, seq: &mut u64) {
    let Some(items) = content.as_array() else {
        return;
    };
    let mut user_parts = Vec::new();
    for item in items {
        let kind = item["type"].as_str().unwrap_or("");
        match (role, kind) {
            ("user", "text") => {
                if let Some(t) = item["text"].as_str().filter(|s| !s.trim().is_empty()) {
                    user_parts.push(t.to_string());
                }
            }
            ("assistant", "text") => {
                if let Some(t) = item["text"].as_str().filter(|s| !s.trim().is_empty()) {
                    *seq += 1;
                    evs.push(EventBody::AssistantText {
                        id: format!("gs-h-{seq}"),
                        text: t.to_string(),
                    });
                }
            }
            ("assistant", "thinking") => {
                if let Some(t) = item["thinking"]
                    .as_str()
                    .or_else(|| item["text"].as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    *seq += 1;
                    evs.push(EventBody::Thinking {
                        id: format!("gs-h-{seq}"),
                        text: t.to_string(),
                    });
                }
            }
            (_, "toolRequest") => {
                let cid = item["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        *seq += 1;
                        format!("gs-tc-{seq}")
                    });
                let val = &item["toolCall"]["value"];
                let name = val["name"].as_str().unwrap_or("tool").to_string();
                let input = val.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let title = truncate(
                    input["command"]
                        .as_str()
                        .or_else(|| input["path"].as_str())
                        .unwrap_or(&name),
                    200,
                );
                evs.push(EventBody::ToolCall {
                    id: cid,
                    name,
                    title,
                    input,
                    diffs: vec![],
                });
            }
            (_, "toolResponse") => {
                let cid = item["id"].as_str().unwrap_or("").to_string();
                let res = &item["toolResult"];
                let is_error = res["status"].as_str() == Some("error")
                    || res["value"]["isError"].as_bool() == Some(true);
                let output = res["value"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let output = if output.is_empty() {
                    res["error"]
                        .as_str()
                        .or_else(|| res["error"]["message"].as_str())
                        .or_else(|| res["value"].as_str())
                        .unwrap_or("")
                        .to_string()
                } else {
                    output
                };
                let output = truncate(&output, 65_536);
                if !cid.is_empty() {
                    evs.push(EventBody::ToolResult {
                        id: cid,
                        output,
                        is_error,
                    });
                }
            }
            _ => {}
        }
    }
    if !user_parts.is_empty() {
        evs.push(EventBody::UserMessage {
            text: user_parts.join("\n"),
            images: vec![],
            origin: None,
        });
    }
}

fn is_hidden_message_metadata(metadata_json: &str) -> bool {
    if metadata_json.trim().is_empty() {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(metadata_json) else {
        return false;
    };
    v["userVisible"].as_bool() == Some(false) || v["user_visible"].as_bool() == Some(false)
}

pub(crate) fn read_goose_db_limited(
    db_path: &Path,
    external_id: &str,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let con = open_db_ro(db_path).ok_or_else(|| session_not_found("Goose", external_id))?;
    if !has_table(&con, "sessions") || !session_exists_in(&con, external_id) {
        return Err(session_not_found("Goose", external_id));
    }
    if !has_table(&con, "messages") {
        return Ok((vec![], false));
    }
    let msg_cols = table_columns(&con, "messages");
    let meta_expr = if msg_cols.contains("metadata_json") {
        "COALESCE(metadata_json, '')"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT role, content_json, {meta_expr} FROM messages WHERE session_id = ?1 ORDER BY id ASC"
    );
    let mut stmt = con.prepare(&sql)?;
    let rows = stmt.query_map([external_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;

    let mut evs = Vec::new();
    let mut seq = 0u64;
    for (role, content_json, metadata_json) in rows.flatten() {
        if is_hidden_message_metadata(&metadata_json) {
            continue;
        }
        let Ok(content) = serde_json::from_str::<Value>(&content_json) else {
            continue;
        };
        push_goose_content(&role, &content, &mut evs, &mut seq);
    }
    let mut truncated = false;
    if let Some(cap) = max_events {
        if evs.len() > cap {
            // Keep the newest `cap` events by draining from the head.
            let drop_n = evs.len() - cap;
            evs.drain(..drop_n);
            truncated = true;
        }
    }
    Ok((evs, truncated))
}

/// Read cached provider inventory models from Goose's SQLite DB as an offline fallback,
/// filtered to the active provider when possible and deduplicated by `model_id`.
pub(crate) fn read_inventory_models(db_path: &Path) -> Vec<ModelOption> {
    let Some(con) = open_db_ro(db_path) else {
        return vec![];
    };
    if !has_table(&con, "provider_inventory_models") {
        return vec![];
    }
    let cols = table_columns(&con, "provider_inventory_models");
    if !cols.contains("model_id") {
        return vec![];
    }
    let name_expr = if cols.contains("name") {
        "COALESCE(name, model_id)"
    } else {
        "model_id"
    };
    let family_expr = if cols.contains("family") {
        "COALESCE(family, '')"
    } else {
        "''"
    };
    let prov_expr = if cols.contains("provider_name") {
        Some("COALESCE(provider_name, '')")
    } else if cols.contains("provider") {
        Some("COALESCE(provider, '')")
    } else if cols.contains("inventory_key") {
        Some("COALESCE(inventory_key, '')")
    } else {
        None
    };
    let order_clause = if cols.contains("ordinal") {
        " ORDER BY ordinal ASC"
    } else {
        ""
    };
    // Do NOT apply a SQL `LIMIT` before filtering by active provider: large multi-provider
    // catalogs (e.g. OpenRouter) would otherwise crowd out the active provider's rows.
    let sql = format!(
        "SELECT model_id, {name_expr}, {family_expr}, {} FROM provider_inventory_models{order_clause}",
        prov_expr.unwrap_or("''")
    );
    let Ok(mut stmt) = con.prepare(&sql) else {
        return vec![];
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return vec![];
    };
    let all: Vec<(String, String, String, String)> = rows
        .flatten()
        .filter(|(id, _, _, _)| !id.is_empty())
        .collect();
    let active_prov = super::provider_auth::active_provider_name();
    let matches_prov = |p: &str, active: &str| -> bool {
        if p.eq_ignore_ascii_case(active) {
            return true;
        }
        p.split_once([':', '/'])
            .is_some_and(|(head, _)| head.eq_ignore_ascii_case(active))
    };
    let filtered: Vec<&(String, String, String, String)> =
        match (prov_expr.is_some(), active_prov.as_deref()) {
            (true, Some(ap)) => {
                let m: Vec<_> = all.iter().filter(|(_, _, _, p)| matches_prov(p, ap)).collect();
                if m.is_empty() {
                    all.iter().collect()
                } else {
                    m
                }
            }
            _ => all.iter().collect(),
        };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (id, name, family, _) in filtered {
        if !seen.insert(id.clone()) {
            continue;
        }
        out.push(ModelOption {
            id: id.clone(),
            name: name.clone(),
            description: family.clone(),
            resolved: String::new(),
            efforts: vec![],
            default_effort: String::new(),
        });
        if out.len() >= 200 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_reads_goose_sqlite_sessions() {
        let root = std::env::temp_dir().join(format!("yi-goose-hist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("sessions.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                description TEXT NOT NULL DEFAULT '',
                session_type TEXT NOT NULL DEFAULT 'user',
                working_dir TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                archived_at TEXT
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content_json TEXT NOT NULL
            );
            INSERT INTO sessions (id, name, working_dir, updated_at)
            VALUES ('gs-1', 'Fix parser', '/repo/app', '2026-11-10 10:00:00');
            INSERT INTO messages (session_id, role, content_json) VALUES
                ('gs-1', 'user', '[{"type":"text","text":"Fix the parser bug"}]'),
                ('gs-1', 'assistant', '[{"type":"thinking","thinking":"Inspecting code"},{"type":"toolRequest","id":"t1","toolCall":{"status":"success","value":{"name":"shell","arguments":{"command":"ls"}}}}]'),
                ('gs-1', 'user', '[{"type":"toolResponse","id":"t1","toolResult":{"status":"success","value":{"content":[{"type":"text","text":"main.rs"}]}}}]'),
                ('gs-1', 'assistant', '[{"type":"text","text":"Done!"}]');
            "#,
        )
        .unwrap();
        drop(con);

        assert!(session_exists(&db, "gs-1"));
        let list = list_goose_db(&db, None);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "gs-1");
        assert_eq!(list[0].title, "Fix parser");
        assert_eq!(list[0].message_count, Some(4));

        let (evs, trunc) = read_goose_db_limited(&db, "gs-1", None).unwrap();
        assert!(!trunc);
        assert_eq!(evs.len(), 5);
        assert!(matches!(evs[0], EventBody::UserMessage { .. }));
        assert!(matches!(evs[1], EventBody::Thinking { .. }));
        assert!(matches!(evs[2], EventBody::ToolCall { .. }));
        assert!(matches!(evs[3], EventBody::ToolResult { .. }));
        assert!(matches!(evs[4], EventBody::AssistantText { .. }));

        // Truncation must retain the newest tail events rather than the oldest head.
        let (tail, was_trunc) = read_goose_db_limited(&db, "gs-1", Some(2)).unwrap();
        assert!(was_trunc);
        assert_eq!(tail.len(), 2);
        assert!(matches!(tail[0], EventBody::ToolResult { .. }));
        assert!(matches!(tail[1], EventBody::AssistantText { .. }));

        // Missing session must return session_not_found error.
        assert!(read_goose_db_limited(&db, "does-not-exist", None).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn supports_legacy_schema_and_filters_hidden_messages() {
        let root = std::env::temp_dir().join(format!("yi-goose-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("sessions.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT NOT NULL DEFAULT '',
                working_dir TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content_json TEXT NOT NULL,
                metadata_json TEXT
            );
            INSERT INTO sessions (id, description, working_dir, updated_at)
            VALUES ('old-1', 'Legacy title', '/repo/old', '2026-10-01 12:00:00');
            INSERT INTO messages (session_id, role, content_json, metadata_json) VALUES
                ('old-1', 'user', '[{"type":"text","text":"Hidden system prompt"}]', '{"userVisible":false}'),
                ('old-1', 'user', '[{"type":"text","text":"Visible prompt"}]', '{"userVisible":true}'),
                ('old-1', 'user', '[{"type":"toolResponse","id":"t2","toolResult":{"status":"error","error":{"message":"permission denied"}}}]', NULL);
            "#,
        )
        .unwrap();
        drop(con);

        let list = list_goose_db(&db, None);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Legacy title");

        let (evs, _) = read_goose_db_limited(&db, "old-1", None).unwrap();
        assert_eq!(evs.len(), 2);
        assert!(matches!(&evs[0], EventBody::UserMessage { text, .. } if text == "Visible prompt"));
        assert!(matches!(
            &evs[1],
            EventBody::ToolResult { output, is_error: true, .. } if output == "permission denied"
        ));

        let _ = std::fs::remove_dir_all(&root);
    }
}
