//! Cursor local session metadata discovery, ACP cache merge, and chat <-> terminal handoff.

use crate::history::mtime_ms;
use crate::util::{now_ms, truncate};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use yi_proto::*;

fn cursor_roots() -> Vec<PathBuf> {
    let home = crate::paths::home();
    let mut roots = vec![home.join(".cursor")];
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            let p = PathBuf::from(xdg.trim()).join("cursor");
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    } else if !cfg!(windows) && !cfg!(target_os = "macos") {
        let p = home.join(".config/cursor");
        if !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

/// Whether Cursor has a persisted local `store.db` for `id` in the requested UI mode.
pub fn cursor_session_exists(id: &str, terminal: bool) -> bool {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return false;
    }
    let roots = cursor_roots();
    if terminal {
        roots.iter().any(|root| {
            std::fs::read_dir(root.join("chats"))
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|w| w.path().join(id).join("store.db").is_file())
        })
    } else {
        roots
            .iter()
            .any(|root| root.join("acp-sessions").join(id).join("store.db").is_file())
    }
}

/// Cursor keeps separate session copies for chat mode (ACP) and the terminal UI.
pub fn cursor_handoff(id: &str, cwd: &str, to_terminal: bool) -> Result<()> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "history.invalidCursorSessionId",
            format!("Invalid Cursor session ID: {id}"),
        )
        .param("id", id)
        .into());
    }
    let root = crate::paths::home().join(".cursor");
    let acp = root.join("acp-sessions").join(id);
    let chats = root.join("chats");
    let chat = std::fs::read_dir(&chats)
        .ok()
        .and_then(|ws| ws.flatten().map(|w| w.path().join(id)).find(|p| p.is_dir()))
        .unwrap_or_else(|| chats.join(format!("{:x}", md5::compute(cwd.as_bytes()))).join(id));
    let (src, dst) = if to_terminal { (acp, chat) } else { (chat, acp) };
    if !src.join("store.db").is_file() {
        return Ok(());
    }
    let newest = |d: &Path| {
        ["store.db", "store.db-wal"]
            .iter()
            .filter_map(|f| std::fs::metadata(d.join(f)).and_then(|m| m.modified()).ok())
            .max()
    };
    if let (Some(a), Some(b)) = (newest(&src), newest(&dst)) {
        if b > a {
            return Ok(());
        }
    }
    std::fs::create_dir_all(&dst)?;
    for f in ["store.db", "store.db-wal", "store.db-shm"] {
        let _ = std::fs::remove_file(dst.join(f));
    }
    for f in ["store.db", "store.db-wal"] {
        if src.join(f).is_file() {
            std::fs::copy(src.join(f), dst.join(f))?;
        }
    }
    if !dst.join("meta.json").is_file() {
        let title = std::fs::read(src.join("meta.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["title"].as_str().map(str::to_string))
            .unwrap_or_default();
        let now = now_ms();
        let meta = if to_terminal {
            json!({"schemaVersion":1,"createdAtMs":now,"hasConversation":true,"title":title,"updatedAtMs":now,"cwd":cwd})
        } else {
            json!({"schemaVersion":1,"cwd":cwd,"title":title})
        };
        std::fs::write(dst.join("meta.json"), serde_json::to_vec(&meta)?)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorMetaJson {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    updated_at_ms: Option<i64>,
    #[serde(default)]
    created_at_ms: Option<i64>,
    #[serde(default)]
    has_conversation: Option<bool>,
}

fn read_cursor_session_dir(dir: &Path, id: String) -> Option<HistoryEntry> {
    let meta_path = dir.join("meta.json");
    let db_path = dir.join("store.db");
    let meta: Option<CursorMetaJson> = std::fs::read(&meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let has_db = db_path.is_file();
    if let Some(ref m) = meta {
        if m.has_conversation == Some(false) && !has_db {
            return None;
        }
    } else if !has_db {
        return None;
    }
    let updated_mtime = ["store.db-wal", "store.db", "meta.json"]
        .iter()
        .filter_map(|f| mtime_ms(&dir.join(f)))
        .max()
        .unwrap_or(0);
    let updated_at = meta
        .as_ref()
        .and_then(|m| m.updated_at_ms.or(m.created_at_ms))
        .unwrap_or(0)
        .max(updated_mtime);
    let cwd = meta
        .as_ref()
        .and_then(|m| m.cwd.as_deref())
        .unwrap_or("")
        .to_string();
    let title = meta
        .as_ref()
        .and_then(|m| m.title.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let file_size = std::fs::metadata(&db_path).ok().map(|m| m.len());
    Some(HistoryEntry {
        agent: Some(AgentId::builtin(super::ID)),
        tool: ToolKind::Cursor,
        id,
        cwd,
        title: truncate(title, 100),
        updated_at,
        message_count: None,
        readable: false,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size,
        noise: false,
    })
}

/// Fast local metadata reader for Cursor (`acp-sessions/*/meta.json` + `chats/*/*/meta.json`).
pub(crate) fn list_cursor_local() -> Vec<HistoryEntry> {
    let mut by_id: HashMap<String, HistoryEntry> = HashMap::new();
    let mut insert_entry = |e: HistoryEntry| {
        if let Some(prev) = by_id.get_mut(&e.id) {
            if e.updated_at > prev.updated_at {
                let old_title = prev.title.clone();
                let old_cwd = prev.cwd.clone();
                *prev = e;
                if prev.title.is_empty() {
                    prev.title = old_title;
                }
                if prev.cwd.is_empty() {
                    prev.cwd = old_cwd;
                }
            } else {
                if prev.title.is_empty() && !e.title.is_empty() {
                    prev.title = e.title;
                }
                if prev.cwd.is_empty() && !e.cwd.is_empty() {
                    prev.cwd = e.cwd;
                }
            }
        } else {
            by_id.insert(e.id.clone(), e);
        }
    };

    for root in cursor_roots() {
        if let Ok(rd) = std::fs::read_dir(root.join("acp-sessions")) {
            for e in rd.flatten() {
                if !e.path().is_dir() {
                    continue;
                }
                let id = e.file_name().to_string_lossy().to_string();
                if let Some(item) = read_cursor_session_dir(&e.path(), id) {
                    insert_entry(item);
                }
            }
        }
        if let Ok(ws) = std::fs::read_dir(root.join("chats")) {
            for w in ws.flatten() {
                if let Ok(chats) = std::fs::read_dir(w.path()) {
                    for c in chats.flatten() {
                        if !c.path().is_dir() {
                            continue;
                        }
                        let id = c.file_name().to_string_lossy().to_string();
                        if let Some(item) = read_cursor_session_dir(&c.path(), id) {
                            insert_entry(item);
                        }
                    }
                }
            }
        }
    }
    by_id.into_values().collect()
}

pub(crate) fn merge_cursor_acp_metadata(local: &mut Vec<HistoryEntry>, acp: &[HistoryEntry]) {
    let mut idx: HashMap<String, usize> = local
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id.clone(), i))
        .collect();
    for a in acp {
        if let Some(&i) = idx.get(&a.id) {
            let e = &mut local[i];
            if e.title.is_empty() && !a.title.is_empty() {
                e.title = a.title.clone();
            }
            if e.cwd.is_empty() && !a.cwd.is_empty() {
                e.cwd = a.cwd.clone();
            }
            if a.updated_at > e.updated_at {
                e.updated_at = a.updated_at;
            }
        } else {
            idx.insert(a.id.clone(), local.len());
            local.push(a.clone());
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_session_dir_reads_acp_and_chat_meta() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("meta.json"),
            r#"{"schemaVersion":1,"cwd":"/data/git/yi-console","title":"Memory Management"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("store.db"), "sqlite").unwrap();
        let e = read_cursor_session_dir(dir.path(), "cur-1".into()).unwrap();
        assert_eq!(e.cwd, "/data/git/yi-console");
        assert_eq!(e.title, "Memory Management");
        assert_eq!(e.file_size, Some(6));
    }
}
