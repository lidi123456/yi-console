//! OpenCode read-only SQLite (`opencode.db`) history listing and offline reading.

use crate::history::session_not_found;
use crate::util::truncate;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use yi_proto::*;

fn open_opencode_db_ro(db_path: &Path) -> Option<rusqlite::Connection> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = rusqlite::Connection::open_with_flags(db_path, flags).ok()?;
    let _ = con.busy_timeout(Duration::from_millis(500));
    Some(con)
}

fn sqlite_table_exists(con: &rusqlite::Connection, table: &str) -> bool {
    con.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [table],
        |_| Ok(true),
    )
    .unwrap_or(false)
}

pub(crate) fn list_opencode_db(db_path: &Path, since_ms: Option<i64>) -> Vec<HistoryEntry> {
    let Some(con) = open_opencode_db_ro(db_path) else {
        return vec![];
    };
    let since = since_ms.unwrap_or(0);
    let mut out = Vec::new();

    if sqlite_table_exists(&con, "session_v2") && sqlite_table_exists(&con, "session_message") {
        let sql = "SELECT s.id, s.directory, COALESCE(s.title, ''), s.time_updated, \
                   (SELECT COUNT(*) FROM session_message m WHERE m.session_id = s.id AND m.type = 'user') AS ucnt \
                   FROM session_v2 s \
                   WHERE s.parent_id IS NULL AND s.time_archived IS NULL AND s.time_updated >= ?1 \
                   ORDER BY s.time_updated DESC";
        if let Ok(mut stmt) = con.prepare(sql) {
            if let Ok(rows) = stmt.query_map([since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            }) {
                for row in rows.flatten() {
                    let (id, cwd, title, updated_at, ucnt) = row;
                    let msg_count = ucnt.max(0) as u32;
                    let is_default_title = title.starts_with("New session - ");
                    out.push(HistoryEntry {
                        agent: Some(AgentId::builtin(crate::agents::opencode::ID)),
                        tool: ToolKind::Opencode,
                        id,
                        cwd,
                        title: if is_default_title && msg_count == 0 { String::new() } else { title },
                        updated_at,
                        message_count: Some(msg_count as u64),
                        readable: true,
                        imported_session_id: None,
                        project_root: None,
                        branch: None,
                        file_size: None,
                        noise: msg_count == 0,
                    });
                }
            }
        }
    } else if sqlite_table_exists(&con, "session") {
        let sql = "SELECT id, directory, COALESCE(title, ''), time_updated \
                   FROM session \
                   WHERE parent_id IS NULL AND time_archived IS NULL AND time_updated >= ?1 \
                   ORDER BY time_updated DESC";
        if let Ok(mut stmt) = con.prepare(sql) {
            if let Ok(rows) = stmt.query_map([since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            }) {
                for (id, cwd, title, updated_at) in rows.flatten() {
                    out.push(HistoryEntry {
                        agent: Some(AgentId::builtin(crate::agents::opencode::ID)),
                        tool: ToolKind::Opencode,
                        id,
                        cwd,
                        title,
                        updated_at,
                        message_count: Some(1),
                        readable: true,
                        imported_session_id: None,
                        project_root: None,
                        branch: None,
                        file_size: None,
                        noise: false,
                    });
                }
            }
        }
    }
    out
}

fn push_opencode_part(evs: &mut Vec<EventBody>, seg_n: &mut u64, part_type: &str, call_id: Option<&str>, data: &Value) {
    match part_type {
        "reasoning" => {
            if let Some(t) = data["text"].as_str().filter(|s| !s.trim().is_empty()) {
                *seg_n += 1;
                evs.push(EventBody::Thinking {
                    id: format!("oc-h-{}", *seg_n),
                    text: t.to_string(),
                });
            }
        }
        "text" => {
            if let Some(t) = data["text"].as_str().filter(|s| !s.trim().is_empty()) {
                *seg_n += 1;
                evs.push(EventBody::AssistantText {
                    id: format!("oc-h-{}", *seg_n),
                    text: t.to_string(),
                });
            }
        }
        "tool" => {
            let cid = call_id
                .or_else(|| data["id"].as_str())
                .or_else(|| data["callID"].as_str())
                .unwrap_or("")
                .to_string();
            let name = data["name"]
                .as_str()
                .or_else(|| data["tool"].as_str())
                .unwrap_or("tool")
                .to_string();
            let state = &data["state"];
            let input = state["input"].clone();
            let title = state["title"]
                .as_str()
                .or_else(|| input["command"].as_str())
                .or_else(|| input["filePath"].as_str())
                .or_else(|| input["path"].as_str())
                .unwrap_or(&name)
                .to_string();
            evs.push(EventBody::ToolCall {
                id: cid.clone(),
                name,
                title,
                input,
                diffs: vec![],
            });
            let status = state["status"].as_str().unwrap_or("");
            if matches!(status, "completed" | "error") {
                let mut output = state["output"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        state["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|c| c["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    });
                if let Some(err) = state["error"].as_str().filter(|s| !s.is_empty()) {
                    if output.is_empty() {
                        output = err.to_string();
                    }
                }
                let mut nonzero_exit = false;
                if let Some(code) = state["metadata"]["exit"].as_i64().filter(|c| *c != 0) {
                    nonzero_exit = true;
                    if !output.is_empty() && !output.ends_with('\n') {
                        output.push('\n');
                    }
                    output.push_str(&format!("exit code: {code}"));
                }
                evs.push(EventBody::ToolResult {
                    id: cid,
                    output: truncate(&output, 64 * 1024),
                    is_error: status == "error" || nonzero_exit,
                });
            }
        }
        _ => {}
    }
}

pub(crate) fn read_opencode_db_limited(
    db_path: &Path,
    id: &str,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool)> {
    let con = open_opencode_db_ro(db_path).ok_or_else(|| session_not_found("OpenCode", id))?;
    let mut evs: Vec<EventBody> = Vec::new();
    let mut seg_n = 0u64;

    if sqlite_table_exists(&con, "session_v2") && sqlite_table_exists(&con, "session_message") {
        let exists: bool = con
            .query_row("SELECT 1 FROM session_v2 WHERE id = ?1 LIMIT 1", [id], |_| Ok(true))
            .unwrap_or(false);
        if !exists {
            return Err(session_not_found("OpenCode", id));
        }

        let mut parts_by_msg: HashMap<String, Vec<(String, Option<String>, Value)>> = HashMap::new();
        if sqlite_table_exists(&con, "session_part") {
            if let Ok(mut pstmt) = con.prepare(
                "SELECT message_id, type, call_id, data FROM session_part WHERE session_id = ?1 ORDER BY message_id, ordinal",
            ) {
                if let Ok(rows) = pstmt.query_map([id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                }) {
                    for (mid, ptype, cid, raw) in rows.flatten() {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                            parts_by_msg.entry(mid).or_default().push((ptype, cid, v));
                        }
                    }
                }
            }
        }

        let mut mstmt = con.prepare(
            "SELECT id, type, data FROM session_message WHERE session_id = ?1 ORDER BY seq, time_created",
        )?;
        let rows = mstmt.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for (mid, mtype, raw) in rows.flatten() {
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            match mtype.as_str() {
                "user" => {
                    if let Some(txt) = data["text"].as_str().filter(|s| !s.trim().is_empty()) {
                        evs.push(EventBody::UserMessage {
                            text: txt.to_string(),
                            images: vec![],
                            origin: None,
                        });
                    }
                }
                "assistant" => {
                    if let Some(parts) = parts_by_msg.get(&mid) {
                        for (ptype, cid, pdata) in parts {
                            push_opencode_part(&mut evs, &mut seg_n, ptype, cid.as_deref(), pdata);
                        }
                    }
                    let tok = &data["tokens"];
                    let usage = Usage {
                        input_tokens: tok["input"].as_u64().unwrap_or(0),
                        output_tokens: tok["output"].as_u64().unwrap_or(0)
                            + tok["reasoning"].as_u64().unwrap_or(0),
                        cache_read_tokens: tok["cache"]["read"].as_u64().unwrap_or(0),
                        cache_write_tokens: tok["cache"]["write"].as_u64().unwrap_or(0),
                        cost_usd: data["cost"].as_f64().unwrap_or(0.0),
                        credits: 0.0,
                    };
                    if usage.input_tokens
                        + usage.output_tokens
                        + usage.cache_read_tokens
                        + usage.cache_write_tokens
                        > 0
                        || usage.cost_usd > 0.0
                    {
                        evs.push(EventBody::Usage { usage });
                    }
                }
                _ => {}
            }
        }
    } else if sqlite_table_exists(&con, "session") && sqlite_table_exists(&con, "message") {
        let exists: bool = con
            .query_row("SELECT 1 FROM session WHERE id = ?1 LIMIT 1", [id], |_| Ok(true))
            .unwrap_or(false);
        if !exists {
            return Err(session_not_found("OpenCode", id));
        }
        let mut parts_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
        if sqlite_table_exists(&con, "part") {
            if let Ok(mut pstmt) = con.prepare(
                "SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY time_created, id",
            ) {
                if let Ok(rows) = pstmt.query_map([id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for (mid, raw) in rows.flatten() {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                            parts_by_msg.entry(mid).or_default().push(v);
                        }
                    }
                }
            }
        }
        let mut mstmt = con.prepare(
            "SELECT id, data FROM message WHERE session_id = ?1 ORDER BY time_created, id",
        )?;
        let rows = mstmt.query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for (mid, raw) in rows.flatten() {
            let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let role = data["role"].as_str().unwrap_or("");
            if role == "user" {
                let text = parts_by_msg
                    .get(&mid)
                    .map(|ps| {
                        ps.iter()
                            .filter(|p| p["type"].as_str() == Some("text"))
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    evs.push(EventBody::UserMessage {
                        text,
                        images: vec![],
                        origin: None,
                    });
                }
            } else if role == "assistant" {
                if let Some(parts) = parts_by_msg.get(&mid) {
                    for p in parts {
                        let ptype = p["type"].as_str().unwrap_or("");
                        push_opencode_part(&mut evs, &mut seg_n, ptype, p["callID"].as_str(), p);
                    }
                }
            }
        }
    } else {
        return Err(session_not_found("OpenCode", id));
    }

    if let Some(limit) = max_events {
        if evs.len() > limit {
            let drop_n = evs.len() - limit;
            evs.drain(0..drop_n);
            return Ok((evs, true));
        }
    }
    Ok((evs, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_v2_sqlite_history_list_and_read() {
        let dir = std::env::temp_dir().join(format!("yi-oc-hist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch(
            r#"
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                directory TEXT NOT NULL,
                title TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                time_archived INTEGER
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE TABLE session_part (
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                type TEXT NOT NULL,
                call_id TEXT,
                data TEXT NOT NULL
            );
            INSERT INTO session_v2 VALUES ('ses_1', NULL, '/tmp/proj', 'Echo test', 1796973378000, 1796973382000, NULL);
            INSERT INTO session_message VALUES ('m1', 'ses_1', 'user', 1, 1796973378100, '{"text":"Run echo hi"}');
            INSERT INTO session_message VALUES ('m2', 'ses_1', 'assistant', 2, 1796973378200, '{"cost":0.01,"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":10,"write":0}}}');
            INSERT INTO session_part VALUES ('m2', 'ses_1', 0, 'tool', 'call_1', '{"type":"tool","id":"call_1","name":"shell","state":{"status":"completed","input":{"command":"echo hi"},"content":[{"type":"text","text":"hi\n"}],"metadata":{"exit":0}}}');
            INSERT INTO session_part VALUES ('m2', 'ses_1', 1, 'tool', 'call_2', '{"type":"tool","id":"call_2","name":"shell","state":{"status":"completed","input":{"command":"false"},"content":[{"type":"text","text":"boom"}],"metadata":{"exit":2}}}');
            INSERT INTO session_part VALUES ('m2', 'ses_1', 2, 'text', NULL, '{"type":"text","text":"DONE"}');
            "#,
        )
        .unwrap();
        drop(con);

        let entries = list_opencode_db(&db, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "ses_1");
        assert_eq!(entries[0].title, "Echo test");
        assert_eq!(entries[0].message_count, Some(1));

        let (evs, truncated) = read_opencode_db_limited(&db, "ses_1", None).unwrap();
        assert!(!truncated);
        assert!(evs.iter().any(|e| matches!(e, EventBody::UserMessage { text, .. } if text == "Run echo hi")));
        assert!(evs.iter().any(|e| matches!(e, EventBody::ToolCall { id, name, .. } if id == "call_1" && name == "shell")));
        assert!(evs.iter().any(|e| matches!(e, EventBody::ToolResult { id, output, is_error: false } if id == "call_1" && output.contains("hi"))));
        assert!(evs.iter().any(|e| matches!(e, EventBody::ToolResult { id, output, is_error: true } if id == "call_2" && output.contains("boom\nexit code: 2"))));
        assert!(evs.iter().any(|e| matches!(e, EventBody::AssistantText { text, .. } if text == "DONE")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
