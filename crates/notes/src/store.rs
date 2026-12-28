//! Sidecar SQLite store (`<app data>/notes.db`) for vault registry, note <-> session links,
//! undo history, AI pending writes, and lightweight preferences. Never pollutes `.md` files.

use crate::types::{
    HistoryEntry, NoteBookmark, NoteSessionLink, NotesSettings, PendingWrite, VaultConfig,
};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_HISTORY: usize = 200;
const MAX_PENDING: usize = 100;

pub struct Store {
    conn: Mutex<Connection>,
    db_path: PathBuf,
}

impl Store {
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "cache_size", -16000)?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS vaults (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                root_path TEXT NOT NULL UNIQUE,
                is_default INTEGER NOT NULL DEFAULT 0,
                daily_folder TEXT NOT NULL DEFAULT 'Daily',
                daily_format TEXT NOT NULL DEFAULT 'YYYY-MM-DD',
                attachment_folder TEXT NOT NULL DEFAULT 'attachments',
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS note_sessions (
                id TEXT PRIMARY KEY,
                vault_id TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                host_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL DEFAULT '',
                title_snapshot TEXT NOT NULL DEFAULT '',
                tool_snapshot TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL,
                UNIQUE(vault_id, rel_path, host_id, session_id)
            );
            CREATE INDEX IF NOT EXISTS idx_ns_note ON note_sessions(vault_id, rel_path);
            CREATE INDEX IF NOT EXISTS idx_ns_session ON note_sessions(host_id, session_id);

            CREATE TABLE IF NOT EXISTS history (
                undo_id TEXT PRIMARY KEY,
                vault_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                from_path TEXT,
                before_raw TEXT,
                after_raw TEXT,
                actor TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hist_ts ON history(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_hist_note ON history(vault_id, rel_path, created_at DESC);

            CREATE TABLE IF NOT EXISTS pending_writes (
                pending_id TEXT PRIMARY KEY,
                vault_id TEXT NOT NULL,
                op TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                proposed_raw TEXT,
                base_etag TEXT,
                summary TEXT NOT NULL,
                host_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_pw_ts ON pending_writes(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_pw_note ON pending_writes(vault_id, rel_path);

            CREATE TABLE IF NOT EXISTS kv (
                k TEXT PRIMARY KEY,
                v TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS bookmarks (
                id TEXT PRIMARY KEY,
                vault_id TEXT NOT NULL,
                parent_id TEXT,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                path TEXT,
                subpath TEXT,
                query TEXT,
                sort_order INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_bm_vault ON bookmarks(vault_id, sort_order, created_at);
            ",
        )?;
        // Lightweight forward migrations for existing notes.db files
        let _ = conn.execute("ALTER TABLE pending_writes ADD COLUMN base_etag TEXT", []);
        let _ = conn.execute("ALTER TABLE pending_writes ADD COLUMN asset_rel_path TEXT", []);
        let _ = conn.execute("ALTER TABLE pending_writes ADD COLUMN proposed_asset_base64 TEXT", []);
        let _ = conn.execute("ALTER TABLE pending_writes ADD COLUMN base_asset_sha256 TEXT", []);
        let _ = conn.execute("ALTER TABLE pending_writes ADD COLUMN link_role TEXT", []);
        let _ = conn.execute("ALTER TABLE pending_writes ADD COLUMN doc_kind TEXT", []);
        let _ = conn.execute("ALTER TABLE history ADD COLUMN asset_rel_path TEXT", []);
        let _ = conn.execute("ALTER TABLE history ADD COLUMN before_asset_base64 TEXT", []);
        let _ = conn.execute("ALTER TABLE history ADD COLUMN after_asset_base64 TEXT", []);
        Ok(Self {
            conn: Mutex::new(conn),
            db_path: path.to_path_buf(),
        })
    }

    pub fn ensure_default_vault(&self, default_dir: &Path) -> Result<VaultConfig> {
        std::fs::create_dir_all(default_dir)?;
        let vaults = self.list_vaults()?;
        if let Some(def) = vaults.into_iter().find(|v| v.is_default) {
            return Ok(def);
        }
        let canon = canonical_display(default_dir);
        let (daily_folder, daily_format, attachment_folder) = sniff_obsidian_prefs(default_dir);
        let v = VaultConfig {
            id: "default".into(),
            name: "Notes".into(),
            root_path: canon,
            is_default: true,
            daily_folder,
            daily_format,
            attachment_folder,
            created_at: now_ms(),
            is_obsidian: default_dir.join(".obsidian").is_dir(),
            available: true,
        };
        self.insert_vault(&v)?;
        Ok(v)
    }

    pub fn insert_vault(&self, v: &VaultConfig) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "INSERT INTO vaults (id, name, root_path, is_default, daily_folder, daily_format, attachment_folder, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                v.id,
                v.name,
                v.root_path,
                if v.is_default { 1i64 } else { 0i64 },
                v.daily_folder,
                v.daily_format,
                v.attachment_folder,
                v.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_vaults(&self) -> Result<Vec<VaultConfig>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT id, name, root_path, is_default, daily_folder, daily_format, attachment_folder, created_at
             FROM vaults ORDER BY is_default DESC, created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let root: String = r.get(2)?;
            let p = Path::new(&root);
            Ok(VaultConfig {
                id: r.get(0)?,
                name: r.get(1)?,
                is_obsidian: p.join(".obsidian").is_dir(),
                available: p.is_dir(),
                root_path: root,
                is_default: r.get::<_, i64>(3)? != 0,
                daily_folder: r.get(4)?,
                daily_format: r.get(5)?,
                attachment_folder: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_vault(&self, id: &str) -> Result<Option<VaultConfig>> {
        Ok(self.list_vaults()?.into_iter().find(|v| v.id == id))
    }

    pub fn remove_vault(&self, id: &str) -> Result<bool> {
        let g = self.conn.lock().unwrap();
        let n = g.execute("DELETE FROM vaults WHERE id = ?1 AND is_default = 0", params![id])?;
        if n > 0 {
            let _ = g.execute("DELETE FROM note_sessions WHERE vault_id = ?1", params![id]);
            let _ = g.execute("DELETE FROM history WHERE vault_id = ?1", params![id]);
            let _ = g.execute("DELETE FROM pending_writes WHERE vault_id = ?1", params![id]);
            let _ = g.execute("DELETE FROM bookmarks WHERE vault_id = ?1", params![id]);
            let _ = g.execute("DELETE FROM kv WHERE k = ?1", params![format!("bookmarks_imported:{id}")]);
            let _ = g.execute("DELETE FROM kv WHERE k = ?1", params![format!("graph_prefs:{id}")]);
        }
        Ok(n > 0)
    }

    pub fn get_settings(&self) -> Result<NotesSettings> {
        let g = self.conn.lock().unwrap();
        let raw: Option<String> = g
            .query_row("SELECT v FROM kv WHERE k = 'settings'", [], |r| r.get(0))
            .optional()?;
        match raw {
            Some(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
            None => Ok(NotesSettings::default()),
        }
    }

    pub fn save_settings(&self, s: &NotesSettings) -> Result<()> {
        let g = self.conn.lock().unwrap();
        let raw = serde_json::to_string(s)?;
        g.execute(
            "INSERT INTO kv (k, v) VALUES ('settings', ?1) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![raw],
        )?;
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        let g = self.conn.lock().unwrap();
        let raw: Option<String> = g
            .query_row("SELECT v FROM kv WHERE k = ?1", params![key], |r| r.get(0))
            .optional()?;
        Ok(raw)
    }

    pub fn set_kv(&self, key: &str, value: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "INSERT INTO kv (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- Note <-> Session sidecar links ----

    pub fn upsert_link(&self, link: &NoteSessionLink) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "INSERT INTO note_sessions (id, vault_id, rel_path, host_id, session_id, role, title_snapshot, tool_snapshot, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(vault_id, rel_path, host_id, session_id) DO UPDATE SET
               role = CASE WHEN excluded.role != '' THEN excluded.role ELSE note_sessions.role END,
               title_snapshot = CASE WHEN excluded.title_snapshot != '' THEN excluded.title_snapshot ELSE note_sessions.title_snapshot END,
               tool_snapshot = CASE WHEN excluded.tool_snapshot != '' THEN excluded.tool_snapshot ELSE note_sessions.tool_snapshot END",
            params![
                link.id,
                link.vault_id,
                link.rel_path,
                link.host_id,
                link.session_id,
                link.role,
                link.title_snapshot,
                link.tool_snapshot,
                link.created_at
            ],
        )?;
        Ok(())
    }

    pub fn remove_link(&self, vault_id: &str, rel_path: &str, host_id: &str, session_id: &str) -> Result<bool> {
        let g = self.conn.lock().unwrap();
        let n = g.execute(
            "DELETE FROM note_sessions WHERE vault_id = ?1 AND rel_path = ?2 AND host_id = ?3 AND session_id = ?4",
            params![vault_id, rel_path, host_id, session_id],
        )?;
        Ok(n > 0)
    }

    pub fn remove_link_by_id(&self, id: &str) -> Result<Option<(String, String)>> {
        let g = self.conn.lock().unwrap();
        let found: Option<(String, String)> = g
            .query_row(
                "SELECT vault_id, rel_path FROM note_sessions WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if found.is_some() {
            g.execute("DELETE FROM note_sessions WHERE id = ?1", params![id])?;
        }
        Ok(found)
    }

    pub fn remove_links_for_session(&self, host_id: &str, session_id: &str) -> Result<usize> {
        let g = self.conn.lock().unwrap();
        let n = g.execute(
            "DELETE FROM note_sessions WHERE host_id = ?1 AND session_id = ?2",
            params![host_id, session_id],
        )?;
        Ok(n)
    }

    pub fn update_session_snapshot(&self, host_id: &str, session_id: &str, title: &str, tool: &str) -> Result<usize> {
        let g = self.conn.lock().unwrap();
        let n = g.execute(
            "UPDATE note_sessions
             SET title_snapshot = CASE WHEN ?3 != '' THEN ?3 ELSE title_snapshot END,
                 tool_snapshot = CASE WHEN ?4 != '' THEN ?4 ELSE tool_snapshot END
             WHERE host_id = ?1 AND session_id = ?2",
            params![host_id, session_id, title, tool],
        )?;
        Ok(n)
    }

    pub fn rename_note_links(&self, vault_id: &str, from_path: &str, to_path: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "UPDATE OR REPLACE note_sessions SET rel_path = ?3 WHERE vault_id = ?1 AND rel_path = ?2",
            params![vault_id, from_path, to_path],
        )?;
        g.execute(
            "UPDATE pending_writes SET rel_path = ?3 WHERE vault_id = ?1 AND rel_path = ?2",
            params![vault_id, from_path, to_path],
        )?;
        g.execute(
            "UPDATE history SET rel_path = ?3 WHERE vault_id = ?1 AND rel_path = ?2",
            params![vault_id, from_path, to_path],
        )?;
        g.execute(
            "UPDATE bookmarks SET path = ?3 WHERE vault_id = ?1 AND path = ?2",
            params![vault_id, from_path, to_path],
        )?;
        Ok(())
    }

    pub fn rename_folder_links(&self, vault_id: &str, from_folder: &str, to_folder: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        let from_prefix = format!("{from_folder}/");
        let to_prefix = format!("{to_folder}/");
        let prefix_len = from_prefix.chars().count() as i64;
        g.execute(
            "UPDATE OR REPLACE note_sessions
             SET rel_path = ?3 || substr(rel_path, ?4 + 1)
             WHERE vault_id = ?1 AND substr(rel_path, 1, ?4) = ?2",
            params![vault_id, from_prefix, to_prefix, prefix_len],
        )?;
        g.execute(
            "UPDATE pending_writes
             SET rel_path = ?3 || substr(rel_path, ?4 + 1)
             WHERE vault_id = ?1 AND substr(rel_path, 1, ?4) = ?2",
            params![vault_id, from_prefix, to_prefix, prefix_len],
        )?;
        g.execute(
            "UPDATE history
             SET rel_path = ?3 || substr(rel_path, ?4 + 1)
             WHERE vault_id = ?1 AND substr(rel_path, 1, ?4) = ?2",
            params![vault_id, from_prefix, to_prefix, prefix_len],
        )?;
        g.execute(
            "UPDATE bookmarks
             SET path = ?3
             WHERE vault_id = ?1 AND path = ?2",
            params![vault_id, from_folder, to_folder],
        )?;
        g.execute(
            "UPDATE bookmarks
             SET path = ?3 || substr(path, ?4 + 1)
             WHERE vault_id = ?1 AND substr(path, 1, ?4) = ?2",
            params![vault_id, from_prefix, to_prefix, prefix_len],
        )?;
        Ok(())
    }

    // ---- Bookmarks (local SQLite; read-only one-time import from .obsidian/bookmarks.json) ----

    pub fn list_bookmarks(&self, vault_id: &str) -> Result<Vec<NoteBookmark>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT id, vault_id, parent_id, kind, title, path, subpath, query, sort_order, created_at
             FROM bookmarks
             WHERE vault_id = ?1
             ORDER BY sort_order ASC, created_at ASC",
        )?;
        let rows = stmt.query_map(params![vault_id], |r| {
            Ok(NoteBookmark {
                id: r.get(0)?,
                vault_id: r.get(1)?,
                parent_id: r.get(2)?,
                kind: r.get(3)?,
                title: r.get(4)?,
                path: r.get(5)?,
                subpath: r.get(6)?,
                query: r.get(7)?,
                sort_order: r.get(8)?,
                created_at: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn add_bookmark(&self, bm: &NoteBookmark, explicit_order: Option<i64>) -> Result<NoteBookmark> {
        let g = self.conn.lock().unwrap();
        let next_order: i64 = match explicit_order {
            Some(o) => o,
            None => {
                let max_o: i64 = g
                    .query_row(
                        "SELECT COALESCE(MAX(sort_order), -1) FROM bookmarks WHERE vault_id = ?1 AND COALESCE(parent_id, '') = COALESCE(?2, '')",
                        params![bm.vault_id, bm.parent_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(-1);
                max_o + 1
            }
        };
        let mut saved = bm.clone();
        saved.sort_order = next_order;
        g.execute(
            "INSERT INTO bookmarks (id, vault_id, parent_id, kind, title, path, subpath, query, sort_order, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                saved.id,
                saved.vault_id,
                saved.parent_id,
                saved.kind,
                saved.title,
                saved.path,
                saved.subpath,
                saved.query,
                saved.sort_order,
                saved.created_at
            ],
        )?;
        Ok(saved)
    }

    fn would_create_bookmark_cycle(g: &Connection, vault_id: &str, id: &str, new_parent: Option<&str>) -> bool {
        let Some(mut cur) = new_parent.map(str::to_string) else {
            return false;
        };
        let mut seen = HashSet::new();
        while !cur.is_empty() {
            if cur == id || !seen.insert(cur.clone()) {
                return true;
            }
            let next: Option<String> = g
                .query_row(
                    "SELECT parent_id FROM bookmarks WHERE vault_id = ?1 AND id = ?2",
                    params![vault_id, cur],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .ok()
                .flatten()
                .flatten();
            match next {
                Some(p) => cur = p,
                None => break,
            }
        }
        false
    }

    pub fn update_bookmark(
        &self,
        vault_id: &str,
        id: &str,
        title: Option<&str>,
        parent_id: Option<Option<&str>>,
        query: Option<&str>,
    ) -> Result<bool> {
        let g = self.conn.lock().unwrap();
        if let Some(pid) = parent_id {
            if Self::would_create_bookmark_cycle(&g, vault_id, id, pid) {
                anyhow::bail!("Bookmark parent cycle detected");
            }
        }
        let mut changed = 0usize;
        if let Some(t) = title {
            changed += g.execute(
                "UPDATE bookmarks SET title = ?3 WHERE vault_id = ?1 AND id = ?2",
                params![vault_id, id, t],
            )?;
        }
        if let Some(pid) = parent_id {
            changed += g.execute(
                "UPDATE bookmarks SET parent_id = ?3 WHERE vault_id = ?1 AND id = ?2",
                params![vault_id, id, pid],
            )?;
        }
        if let Some(q) = query {
            changed += g.execute(
                "UPDATE bookmarks SET query = ?3 WHERE vault_id = ?1 AND id = ?2",
                params![vault_id, id, q],
            )?;
        }
        Ok(changed > 0)
    }

    pub fn reorder_bookmarks(&self, vault_id: &str, ordered_ids: &[String], parent_id: Option<&str>) -> Result<()> {
        let g = self.conn.lock().unwrap();
        for id in ordered_ids {
            if Self::would_create_bookmark_cycle(&g, vault_id, id, parent_id) {
                anyhow::bail!("Bookmark parent cycle detected");
            }
        }
        for (idx, id) in ordered_ids.iter().enumerate() {
            g.execute(
                "UPDATE bookmarks SET sort_order = ?3, parent_id = ?4 WHERE vault_id = ?1 AND id = ?2",
                params![vault_id, id, idx as i64, parent_id],
            )?;
        }
        Ok(())
    }

    pub fn remove_bookmark(&self, vault_id: &str, id: &str) -> Result<bool> {
        let g = self.conn.lock().unwrap();
        // Recursively delete any descendants when removing a bookmark group (cycle-safe)
        let mut visited = HashSet::new();
        let mut to_delete = Vec::new();
        if visited.insert(id.to_string()) {
            to_delete.push(id.to_string());
        }
        let mut idx = 0;
        while idx < to_delete.len() {
            let cur = to_delete[idx].clone();
            idx += 1;
            let mut stmt = g.prepare("SELECT id FROM bookmarks WHERE vault_id = ?1 AND parent_id = ?2")?;
            let kids: Vec<String> = stmt
                .query_map(params![vault_id, cur], |r| r.get(0))?
                .filter_map(Result::ok)
                .collect();
            for k in kids {
                if visited.insert(k.clone()) {
                    to_delete.push(k);
                }
            }
        }
        let mut removed = 0usize;
        for bid in to_delete {
            removed += g.execute(
                "DELETE FROM bookmarks WHERE vault_id = ?1 AND id = ?2",
                params![vault_id, bid],
            )?;
        }
        Ok(removed > 0)
    }

    /// Read-only one-time import of `<vault>/.obsidian/bookmarks.json` into local `bookmarks` table.
    /// Runs atomically inside a single SQLite transaction under the store lock so concurrent `list`
    /// calls never double-import, reuses existing groups on explicit re-import, and validates all paths.
    pub fn import_obsidian_bookmarks_if_needed(
        &self,
        vault_id: &str,
        vault_root: &Path,
        force: bool,
    ) -> Result<usize> {
        let kv_key = format!("bookmarks_imported:{vault_id}");
        let obs_path = vault_root.join(".obsidian").join("bookmarks.json");

        // Fast-path check before reading disk when already imported
        if !force {
            let g = self.conn.lock().unwrap();
            let already: Option<String> = g
                .query_row("SELECT v FROM kv WHERE k = ?1", params![&kv_key], |r| r.get(0))
                .optional()?;
            if already.is_some() {
                return Ok(0);
            }
        }

        let parsed: Option<Value> = std::fs::read_to_string(&obs_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());

        let g = self.conn.lock().unwrap();
        g.execute_batch("BEGIN IMMEDIATE")?;
        let tx_res: Result<usize> = (|| {
            if !force {
                let already: Option<String> = g
                    .query_row("SELECT v FROM kv WHERE k = ?1", params![&kv_key], |r| r.get(0))
                    .optional()?;
                if already.is_some() {
                    return Ok(0);
                }
            }

            let mut seen: HashSet<(String, Option<String>, Option<String>, Option<String>)> = HashSet::new();
            let mut group_map: std::collections::HashMap<(Option<String>, String), String> =
                std::collections::HashMap::new();
            let mut next_order_by_parent: std::collections::HashMap<Option<String>, i64> =
                std::collections::HashMap::new();
            {
                let mut stmt = g.prepare(
                    "SELECT id, parent_id, kind, title, path, subpath, query, sort_order FROM bookmarks WHERE vault_id = ?1",
                )?;
                let rows = stmt.query_map(params![vault_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                })?;
                for r in rows {
                    let (id, pid, kind, title, path, subpath, query, sort_order) = r?;
                    let entry = next_order_by_parent.entry(pid.clone()).or_insert(0);
                    *entry = (*entry).max(sort_order + 1);
                    if kind == "group" {
                        group_map.insert((pid, title.to_lowercase()), id);
                    } else {
                        seen.insert((kind, path, subpath, query));
                    }
                }
            }

            let mut alloc_order = |pid: &Option<String>| -> i64 {
                let slot = next_order_by_parent.entry(pid.clone()).or_insert(0);
                let val = *slot;
                *slot += 1;
                val
            };

            let mut imported = 0usize;
            if let Some(items) = parsed.as_ref().and_then(|v| v["items"].as_array()) {
                let mut stack: Vec<(Option<String>, &Value)> = items
                    .iter()
                    .rev()
                    .map(|v| (None, v))
                    .collect();
                let now = now_ms();
                while let Some((parent_id, item)) = stack.pop() {
                    let raw_type = item["type"].as_str().unwrap_or("");
                    let raw_title = item["title"].as_str().map(str::trim).unwrap_or("");
                    match raw_type {
                        "group" => {
                            let title = if raw_title.is_empty() { "Group" } else { raw_title };
                            let gkey = (parent_id.clone(), title.to_lowercase());
                            let gid = if let Some(existing_id) = group_map.get(&gkey) {
                                existing_id.clone()
                            } else {
                                let new_gid = format!("bm-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                                let order = alloc_order(&parent_id);
                                g.execute(
                                    "INSERT INTO bookmarks (id, vault_id, parent_id, kind, title, path, subpath, query, sort_order, created_at)
                                     VALUES (?1, ?2, ?3, 'group', ?4, NULL, NULL, NULL, ?5, ?6)",
                                    params![new_gid, vault_id, parent_id, title, order, now],
                                )?;
                                group_map.insert(gkey, new_gid.clone());
                                imported += 1;
                                new_gid
                            };
                            if let Some(children) = item["items"].as_array() {
                                for child in children.iter().rev() {
                                    stack.push((Some(gid.clone()), child));
                                }
                            }
                        }
                        "file" => {
                            let Some(raw_p) = item["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                                continue;
                            };
                            let Ok(path) = crate::vault::normalize_rel_path(raw_p) else { continue };
                            let subpath = item["subpath"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                            let kind = match subpath.as_deref() {
                                Some(sp) if sp.starts_with("#^") || sp.starts_with('^') => "block",
                                Some(_) => "heading",
                                None => "file",
                            };
                            let key = (kind.to_string(), Some(path.clone()), subpath.clone(), None);
                            if !seen.insert(key) {
                                continue;
                            }
                            let default_title = path
                                .rsplit('/')
                                .next()
                                .unwrap_or(&path)
                                .trim_end_matches(".md");
                            let title = if raw_title.is_empty() { default_title } else { raw_title };
                            let order = alloc_order(&parent_id);
                            let bid = format!("bm-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                            g.execute(
                                "INSERT INTO bookmarks (id, vault_id, parent_id, kind, title, path, subpath, query, sort_order, created_at)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9)",
                                params![bid, vault_id, parent_id, kind, title, path, subpath, order, now],
                            )?;
                            imported += 1;
                        }
                        "folder" => {
                            let Some(raw_p) = item["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                                continue;
                            };
                            let Ok(path) = crate::vault::normalize_folder(raw_p) else { continue };
                            if path.is_empty() {
                                continue;
                            }
                            let key = ("folder".to_string(), Some(path.clone()), None, None);
                            if !seen.insert(key) {
                                continue;
                            }
                            let title = if raw_title.is_empty() {
                                path.rsplit('/').next().unwrap_or(&path)
                            } else {
                                raw_title
                            };
                            let order = alloc_order(&parent_id);
                            let bid = format!("bm-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                            g.execute(
                                "INSERT INTO bookmarks (id, vault_id, parent_id, kind, title, path, subpath, query, sort_order, created_at)
                                 VALUES (?1, ?2, ?3, 'folder', ?4, ?5, NULL, NULL, ?6, ?7)",
                                params![bid, vault_id, parent_id, title, path, order, now],
                            )?;
                            imported += 1;
                        }
                        "search" => {
                            let query = item["query"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                            let Some(query) = query else { continue };
                            let key = ("search".to_string(), None, None, Some(query.clone()));
                            if !seen.insert(key) {
                                continue;
                            }
                            let title = if raw_title.is_empty() { query.as_str() } else { raw_title };
                            let order = alloc_order(&parent_id);
                            let bid = format!("bm-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                            g.execute(
                                "INSERT INTO bookmarks (id, vault_id, parent_id, kind, title, path, subpath, query, sort_order, created_at)
                                 VALUES (?1, ?2, ?3, 'search', ?4, NULL, NULL, ?5, ?6, ?7)",
                                params![bid, vault_id, parent_id, title, query, order, now],
                            )?;
                            imported += 1;
                        }
                        _ => {}
                    }
                }
            }

            g.execute(
                "INSERT INTO kv (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![kv_key, now_ms().to_string()],
            )?;
            Ok(imported)
        })();
        match tx_res {
            Ok(count) => {
                g.execute_batch("COMMIT")?;
                Ok(count)
            }
            Err(e) => {
                let _ = g.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    pub fn delete_folder_metadata(&self, vault_id: &str, folder: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        let clean = folder.trim_matches('/');
        let prefix = format!("{clean}/");
        let len = prefix.chars().count() as i64;
        for table in ["note_sessions", "pending_writes"] {
            let sql = format!(
                "DELETE FROM {table} WHERE vault_id = ?1 AND substr(rel_path, 1, ?3) = ?2"
            );
            g.execute(&sql, params![vault_id, prefix, len])?;
        }
        g.execute(
            "DELETE FROM history WHERE vault_id = ?1 AND (substr(rel_path, 1, ?3) = ?2 OR substr(from_path, 1, ?3) = ?2)",
            params![vault_id, prefix, len],
        )?;
        g.execute(
            "DELETE FROM bookmarks WHERE vault_id = ?1 AND (path = ?2 OR substr(path, 1, ?4) = ?3)",
            params![vault_id, clean, prefix, len],
        )?;
        Ok(())
    }

    pub fn delete_note_metadata(&self, vault_id: &str, rel_path: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        // Match exact `rel_path` only so permanently deleting `.trash/<name>.md` never wipes
        // metadata (history, session links, pending writes, bookmarks) belonging to a live `<name>.md`.
        g.execute(
            "DELETE FROM note_sessions WHERE vault_id = ?1 AND rel_path = ?2",
            params![vault_id, rel_path],
        )?;
        g.execute(
            "DELETE FROM pending_writes WHERE vault_id = ?1 AND rel_path = ?2",
            params![vault_id, rel_path],
        )?;
        // Also clear tombstones whose `from_path` points to this exact trashed file so permanently deleted notes cannot be resurrected via `notes.undo`.
        g.execute(
            "DELETE FROM history WHERE vault_id = ?1 AND (rel_path = ?2 OR from_path = ?2)",
            params![vault_id, rel_path],
        )?;
        g.execute(
            "DELETE FROM bookmarks WHERE vault_id = ?1 AND path = ?2",
            params![vault_id, rel_path],
        )?;
        Ok(())
    }

    /// Remove stale soft-delete tombstones pointing to a trashed file that has just been restored.
    pub fn delete_trash_tombstones(&self, vault_id: &str, trash_path: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "DELETE FROM history WHERE vault_id = ?1 AND kind = 'delete' AND from_path = ?2",
            params![vault_id, trash_path],
        )?;
        Ok(())
    }

    /// Purge sidecar metadata (`note_sessions`, `pending_writes`, `history`) for emptied trash entries
    /// while preserving metadata for any active note occupying the same relative path and for any trash
    /// files that still remain on disk (e.g. skipped external symlinks or partial I/O failures).
    pub fn purge_trash_metadata(
        &self,
        vault_id: &str,
        deleted_trash_paths: &[String],
        active_note_paths: &HashSet<String>,
        remaining_trash_paths: &HashSet<String>,
    ) -> Result<()> {
        let g = self.conn.lock().unwrap();
        let remaining_norm: HashSet<String> = remaining_trash_paths
            .iter()
            .map(|p| normalize_trash_path(p))
            .collect();
        let mut remaining_orig: HashSet<String> = remaining_norm
            .iter()
            .filter_map(|p| strip_trash_prefix(p).map(str::to_string))
            .collect();

        let mut candidate_orig: HashSet<String> = HashSet::new();
        for p in deleted_trash_paths {
            if let Some(clean) = strip_trash_prefix(p) {
                candidate_orig.insert(clean.to_string());
            }
        }

        // Inspect soft-delete history rows pointing into `.trash/` (ASCII case-insensitive):
        // remove only those whose trashed file is gone from disk and record their original paths.
        let mut stale_history_ids: Vec<String> = Vec::new();
        {
            let mut stmt = g.prepare(
                "SELECT undo_id, rel_path, from_path FROM history
                 WHERE vault_id = ?1 AND lower(substr(from_path, 1, 7)) = '.trash/'",
            )?;
            let rows = stmt.query_map(params![vault_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (undo_id, orig_rel, from_path) = r?;
                let norm_from = normalize_trash_path(&from_path);
                if remaining_norm.contains(&norm_from) {
                    remaining_orig.insert(orig_rel);
                } else {
                    stale_history_ids.push(undo_id);
                    candidate_orig.insert(orig_rel);
                }
            }
        }
        for undo_id in stale_history_ids {
            g.execute("DELETE FROM history WHERE undo_id = ?1", params![undo_id])?;
        }

        // Clean direct `.trash/...` rows whose files are no longer remaining on disk.
        if remaining_norm.is_empty() {
            for table in ["note_sessions", "pending_writes", "history"] {
                let sql = format!(
                    "DELETE FROM {table} WHERE vault_id = ?1 AND lower(substr(rel_path, 1, 7)) = '.trash/'"
                );
                g.execute(&sql, params![vault_id])?;
            }
            g.execute(
                "DELETE FROM bookmarks WHERE vault_id = ?1 AND lower(substr(path, 1, 7)) = '.trash/'",
                params![vault_id],
            )?;
        } else {
            for table in ["note_sessions", "pending_writes", "history"] {
                let mut stale_rel_paths: Vec<String> = Vec::new();
                {
                    let sql = format!(
                        "SELECT DISTINCT rel_path FROM {table}
                         WHERE vault_id = ?1 AND lower(substr(rel_path, 1, 7)) = '.trash/'"
                    );
                    let mut stmt = g.prepare(&sql)?;
                    let rows = stmt.query_map(params![vault_id], |r| r.get::<_, String>(0))?;
                    for r in rows {
                        let rp = r?;
                        if !remaining_norm.contains(&normalize_trash_path(&rp)) {
                            stale_rel_paths.push(rp);
                        }
                    }
                }
                let del_sql = format!("DELETE FROM {table} WHERE vault_id = ?1 AND rel_path = ?2");
                for rp in stale_rel_paths {
                    g.execute(&del_sql, params![vault_id, rp])?;
                }
            }
            let mut stale_bm_paths: Vec<String> = Vec::new();
            {
                let mut stmt = g.prepare(
                    "SELECT DISTINCT path FROM bookmarks
                     WHERE vault_id = ?1 AND lower(substr(path, 1, 7)) = '.trash/'",
                )?;
                let rows = stmt.query_map(params![vault_id], |r| r.get::<_, String>(0))?;
                for r in rows {
                    let rp = r?;
                    if !remaining_norm.contains(&normalize_trash_path(&rp)) {
                        stale_bm_paths.push(rp);
                    }
                }
            }
            for rp in stale_bm_paths {
                g.execute(
                    "DELETE FROM bookmarks WHERE vault_id = ?1 AND path = ?2",
                    params![vault_id, rp],
                )?;
            }
        }

        // Purge orphaned metadata for original paths only when neither an active note nor a remaining
        // trashed copy still exists for that path.
        for orig in candidate_orig {
            if active_note_paths.contains(&orig) || remaining_orig.contains(&orig) {
                continue;
            }
            g.execute(
                "DELETE FROM note_sessions WHERE vault_id = ?1 AND rel_path = ?2",
                params![vault_id, orig],
            )?;
            g.execute(
                "DELETE FROM pending_writes WHERE vault_id = ?1 AND rel_path = ?2",
                params![vault_id, orig],
            )?;
            g.execute(
                "DELETE FROM history WHERE vault_id = ?1 AND rel_path = ?2",
                params![vault_id, orig],
            )?;
            g.execute(
                "DELETE FROM bookmarks WHERE vault_id = ?1 AND path = ?2",
                params![vault_id, orig],
            )?;
        }
        Ok(())
    }

    pub fn links_for_vault(&self, vault_id: &str) -> Result<Vec<NoteSessionLink>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT id, vault_id, rel_path, host_id, session_id, role, title_snapshot, tool_snapshot, created_at
             FROM note_sessions WHERE vault_id = ?1 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![vault_id], row_to_link)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn links_for_note(&self, vault_id: &str, rel_path: &str) -> Result<Vec<NoteSessionLink>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT id, vault_id, rel_path, host_id, session_id, role, title_snapshot, tool_snapshot, created_at
             FROM note_sessions WHERE vault_id = ?1 AND rel_path = ?2 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![vault_id, rel_path], row_to_link)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn links_for_session(&self, host_id: &str, session_id: &str) -> Result<Vec<NoteSessionLink>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT id, vault_id, rel_path, host_id, session_id, role, title_snapshot, tool_snapshot, created_at
             FROM note_sessions WHERE host_id = ?1 AND session_id = ?2 ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![host_id, session_id], row_to_link)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---- Undo history ----

    pub fn push_history(&self, entry: &HistoryEntry) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "INSERT INTO history (undo_id, vault_id, kind, rel_path, from_path, before_raw, after_raw, asset_rel_path, before_asset_base64, after_asset_base64, actor, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                entry.undo_id,
                entry.vault_id,
                entry.kind,
                entry.rel_path,
                entry.from_path,
                entry.before_raw,
                entry.after_raw,
                entry.asset_rel_path,
                entry.before_asset_base64,
                entry.after_asset_base64,
                entry.actor,
                entry.created_at
            ],
        )?;
        // Trim oldest entries beyond MAX_HISTORY
        let _ = g.execute(
            "DELETE FROM history WHERE undo_id NOT IN (SELECT undo_id FROM history ORDER BY created_at DESC LIMIT ?1)",
            params![MAX_HISTORY as i64],
        );
        Ok(())
    }

    pub fn push_history_coalesced(&self, entry: &HistoryEntry, coalesce_window_ms: i64) -> Result<String> {
        if coalesce_window_ms > 0 && entry.kind == "overwrite" && entry.actor == "user" {
            let g = self.conn.lock().unwrap();
            let recent: Option<(String, String, String, i64)> = g
                .query_row(
                    "SELECT undo_id, kind, actor, created_at FROM history
                     WHERE vault_id = ?1 AND rel_path = ?2
                     ORDER BY created_at DESC LIMIT 1",
                    params![entry.vault_id, entry.rel_path],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            if let Some((prev_id, prev_kind, prev_actor, prev_ts)) = recent {
                if prev_kind == "overwrite"
                    && prev_actor == "user"
                    && entry.created_at.saturating_sub(prev_ts) <= coalesce_window_ms
                {
                    g.execute(
                        "UPDATE history SET after_raw = ?2, created_at = ?3 WHERE undo_id = ?1",
                        params![prev_id, entry.after_raw, entry.created_at],
                    )?;
                    return Ok(prev_id);
                }
            }
        }
        self.push_history(entry)?;
        Ok(entry.undo_id.clone())
    }

    pub fn list_history_for_note(&self, vault_id: &str, rel_path: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT undo_id, vault_id, kind, rel_path, from_path, before_raw, after_raw, asset_rel_path, before_asset_base64, after_asset_base64, actor, created_at
             FROM history
             WHERE vault_id = ?1 AND rel_path = ?2 AND kind != 'delete' AND before_raw IS NOT NULL
             ORDER BY created_at DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![vault_id, rel_path, limit.clamp(1, 50) as i64], row_to_history)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_history(&self, undo_id: &str) -> Result<Option<HistoryEntry>> {
        let g = self.conn.lock().unwrap();
        g.query_row(
            "SELECT undo_id, vault_id, kind, rel_path, from_path, before_raw, after_raw, asset_rel_path, before_asset_base64, after_asset_base64, actor, created_at
             FROM history WHERE undo_id = ?1",
            params![undo_id],
            row_to_history,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn delete_history(&self, undo_id: &str) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute("DELETE FROM history WHERE undo_id = ?1", params![undo_id])?;
        Ok(())
    }

    /// Delete older non-tombstone history rows for a single note beyond the newest `keep` snapshots
    /// directly in SQLite without loading `before_raw` / `after_raw` / asset blobs into RAM.
    pub fn trim_history_for_note(&self, vault_id: &str, rel_path: &str, keep: usize) -> Result<usize> {
        let g = self.conn.lock().unwrap();
        let n = g.execute(
            "DELETE FROM history
             WHERE vault_id = ?1 AND rel_path = ?2 AND kind != 'delete'
               AND undo_id NOT IN (
                   SELECT undo_id FROM history
                   WHERE vault_id = ?1 AND rel_path = ?2 AND kind != 'delete'
                   ORDER BY created_at DESC, rowid DESC
                   LIMIT ?3
               )",
            params![vault_id, rel_path, keep as i64],
        )?;
        Ok(n)
    }

    // ---- Pending AI writes ----

    pub fn push_pending(&self, pw: &PendingWrite) -> Result<()> {
        let g = self.conn.lock().unwrap();
        g.execute(
            "INSERT OR REPLACE INTO pending_writes (pending_id, vault_id, op, rel_path, proposed_raw, base_etag, asset_rel_path, proposed_asset_base64, base_asset_sha256, summary, host_id, session_id, link_role, doc_kind, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                pw.pending_id,
                pw.vault_id,
                pw.op,
                pw.rel_path,
                pw.proposed_raw,
                pw.base_etag,
                pw.asset_rel_path,
                pw.proposed_asset_base64,
                pw.base_asset_sha256,
                pw.summary,
                pw.host_id,
                pw.session_id,
                pw.link_role,
                pw.doc_kind,
                pw.created_at
            ],
        )?;
        let _ = g.execute(
            "DELETE FROM pending_writes WHERE pending_id NOT IN (SELECT pending_id FROM pending_writes ORDER BY created_at DESC LIMIT ?1)",
            params![MAX_PENDING as i64],
        );
        Ok(())
    }

    pub fn list_pending(&self) -> Result<Vec<PendingWrite>> {
        let g = self.conn.lock().unwrap();
        let mut stmt = g.prepare(
            "SELECT pending_id, vault_id, op, rel_path, proposed_raw, base_etag, asset_rel_path, proposed_asset_base64, base_asset_sha256, summary, host_id, session_id, link_role, doc_kind, created_at
             FROM pending_writes ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_pending)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_pending(&self, pending_id: &str) -> Result<Option<PendingWrite>> {
        let g = self.conn.lock().unwrap();
        g.query_row(
            "SELECT pending_id, vault_id, op, rel_path, proposed_raw, base_etag, asset_rel_path, proposed_asset_base64, base_asset_sha256, summary, host_id, session_id, link_role, doc_kind, created_at
             FROM pending_writes WHERE pending_id = ?1",
            params![pending_id],
            row_to_pending,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn delete_pending(&self, pending_id: &str) -> Result<bool> {
        let g = self.conn.lock().unwrap();
        let n = g.execute("DELETE FROM pending_writes WHERE pending_id = ?1", params![pending_id])?;
        Ok(n > 0)
    }
}

fn row_to_history(r: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    Ok(HistoryEntry {
        undo_id: r.get(0)?,
        vault_id: r.get(1)?,
        kind: r.get(2)?,
        rel_path: r.get(3)?,
        from_path: r.get(4)?,
        before_raw: r.get(5)?,
        after_raw: r.get(6)?,
        asset_rel_path: r.get(7)?,
        before_asset_base64: r.get(8)?,
        after_asset_base64: r.get(9)?,
        actor: r.get(10)?,
        created_at: r.get(11)?,
    })
}

fn row_to_pending(r: &rusqlite::Row<'_>) -> rusqlite::Result<PendingWrite> {
    Ok(PendingWrite {
        pending_id: r.get(0)?,
        vault_id: r.get(1)?,
        op: r.get(2)?,
        rel_path: r.get(3)?,
        proposed_raw: r.get(4)?,
        base_etag: r.get(5)?,
        asset_rel_path: r.get(6)?,
        proposed_asset_base64: r.get(7)?,
        base_asset_sha256: r.get(8)?,
        summary: r.get(9)?,
        host_id: r.get(10)?,
        session_id: r.get(11)?,
        link_role: r.get(12)?,
        doc_kind: r.get(13)?,
        created_at: r.get(14)?,
    })
}

fn row_to_link(r: &rusqlite::Row<'_>) -> rusqlite::Result<NoteSessionLink> {
    Ok(NoteSessionLink {
        id: r.get(0)?,
        vault_id: r.get(1)?,
        rel_path: r.get(2)?,
        host_id: r.get(3)?,
        session_id: r.get(4)?,
        role: r.get(5)?,
        title_snapshot: r.get(6)?,
        tool_snapshot: r.get(7)?,
        created_at: r.get(8)?,
    })
}

fn strip_trash_prefix(path: &str) -> Option<&str> {
    let head = path.get(..7)?;
    if head.eq_ignore_ascii_case(".trash/") {
        Some(&path[7..])
    } else {
        None
    }
}

fn normalize_trash_path(path: &str) -> String {
    match strip_trash_prefix(path) {
        Some(rest) => format!(".trash/{rest}"),
        None => path.to_string(),
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Canonicalize a directory path for storage (stripping Windows `\\?\` extended prefix for readability).
pub fn canonical_display(p: &Path) -> String {
    let resolved: PathBuf = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = resolved.to_string_lossy().to_string();
    #[cfg(windows)]
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    s
}

/// Read-only inspection of `.obsidian/app.json` and `.obsidian/daily-notes.json` when mounting an Obsidian vault.
pub fn sniff_obsidian_prefs(root: &Path) -> (String, String, String) {
    let mut daily_folder = "Daily".to_string();
    let mut daily_format = "YYYY-MM-DD".to_string();
    let mut attachment_folder = "attachments".to_string();

    if let Ok(raw) = std::fs::read_to_string(root.join(".obsidian").join("app.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(af) = v["attachmentFolderPath"].as_str() {
                let clean = af.trim().trim_start_matches("./").trim_matches('/');
                if !clean.is_empty() && !clean.contains("..") {
                    attachment_folder = clean.to_string();
                }
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string(root.join(".obsidian").join("daily-notes.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(df) = v["folder"].as_str() {
                let clean = df.trim().trim_matches('/');
                if !clean.contains("..") {
                    daily_folder = clean.to_string();
                }
            }
            if let Some(fmt) = v["format"].as_str() {
                let clean = fmt.trim();
                if !clean.is_empty() && !clean.contains("..") {
                    daily_format = clean.to_string();
                }
            }
        }
    }
    (daily_folder, daily_format, attachment_folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn migrates_legacy_pending_writes_and_settings_and_roundtrips_new_fields() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("notes.db");
        // Seed a pre-Phase-0 SQLite schema without link_role/doc_kind and legacy NotesSettings JSON
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE vaults (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    root_path TEXT NOT NULL UNIQUE,
                    is_default INTEGER NOT NULL DEFAULT 0,
                    daily_folder TEXT NOT NULL DEFAULT 'Daily',
                    daily_format TEXT NOT NULL DEFAULT 'YYYY-MM-DD',
                    attachment_folder TEXT NOT NULL DEFAULT 'attachments',
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE pending_writes (
                    pending_id TEXT PRIMARY KEY,
                    vault_id TEXT NOT NULL,
                    op TEXT NOT NULL,
                    rel_path TEXT NOT NULL,
                    proposed_raw TEXT,
                    base_etag TEXT,
                    summary TEXT NOT NULL,
                    host_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                INSERT INTO kv (k, v) VALUES ('settings', '{\"mcpEnabled\":true,\"writePolicy\":\"confirm\"}');
                INSERT INTO pending_writes (pending_id, vault_id, op, rel_path, proposed_raw, base_etag, summary, host_id, session_id, created_at)
                VALUES ('pw-legacy', 'default', 'create', 'Old.md', '# Old', NULL, 'legacy create', 'local', 's1', 100);
                ",
            )
            .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let settings = store.get_settings().unwrap();
        assert_eq!(settings.write_policy, "confirm");
        assert!(settings.artifact_enabled);
        assert_eq!(settings.artifact_folder, "AI Artifacts");
        assert_eq!(settings.artifact_group_by, "project");
        assert_eq!(settings.artifact_write_mode, "direct");
        assert!(settings.allow_artifacts_in_plan);

        let existing = store.get_pending("pw-legacy").unwrap().unwrap();
        assert_eq!(existing.link_role, None);
        assert_eq!(existing.doc_kind, None);

        store
            .push_pending(&PendingWrite {
                pending_id: "pw-new".into(),
                vault_id: "default".into(),
                op: "create".into(),
                rel_path: "AI Artifacts/demo.ipynb".into(),
                proposed_raw: Some("{}".into()),
                base_etag: None,
                asset_rel_path: None,
                proposed_asset_base64: None,
                base_asset_sha256: None,
                summary: "Create artifact notebook".into(),
                host_id: "local".into(),
                session_id: "s2".into(),
                link_role: Some("artifact".into()),
                doc_kind: Some("notebook".into()),
                created_at: 200,
            })
            .unwrap();
        let fetched = store.get_pending("pw-new").unwrap().unwrap();
        assert_eq!(fetched.link_role.as_deref(), Some("artifact"));
        assert_eq!(fetched.doc_kind.as_deref(), Some("notebook"));
    }
}
