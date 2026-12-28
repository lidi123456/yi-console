//! Dedicated FTS5 full-text search index (`<app data>/notes-search.db`).
//!
//! Kept strictly separate from `notes.db` so bulk vault indexing and Stage 1 FTS5 queries never
//! contend on the sidecar metadata SQLite connection. Uses SQLite FTS5 `trigram` over NFC-folded
//! text for true arbitrary-substring (prefix, infix, suffix) ASCII + CJK recall, while exact
//! case-sensitive / structural (`line:`, `block:`, `section:`, `task:`) verification reads only
//! narrowed candidates from disk in Stage 2.

use crate::vault::{nfc_lower, VaultIndex};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

const SCHEMA_VERSION: &str = "2";
/// Maximum UTF-8 bytes of body text written per document into FTS5 (prevents pathological multi-MB index bloat).
const MAX_FTS_BODY_BYTES: usize = 256 * 1024;
/// Maximum UTF-8 bytes per indexed PDF page text.
const MAX_PDF_PAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct PdfPageHit {
    pub rel_path: String,
    pub etag: String,
    pub page_num: usize,
    pub text: String,
}

pub struct SearchDb {
    conn: Mutex<Connection>,
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

impl SearchDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "cache_size", -16000)?;

        init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Incrementally synchronize a vault's `VaultIndex` into `search_docs` and `search_fts`.
    /// Unchanged `(rel_path, etag)` entries are skipped in O(1); all mutations run atomically in
    /// one `BEGIN IMMEDIATE` transaction.
    pub fn sync_vault(&self, vault_id: &str, idx: &VaultIndex) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<()> {
            let mut existing: HashMap<String, (i64, String)> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT doc_id, rel_path, etag FROM search_docs WHERE vault_id = ?1",
                )?;
                let mut rows = stmt.query(params![vault_id])?;
                while let Some(r) = rows.next()? {
                    let doc_id: i64 = r.get(0)?;
                    let rel_path: String = r.get(1)?;
                    let etag: String = r.get(2)?;
                    existing.insert(rel_path, (doc_id, etag));
                }
            }

            let mut del_fts = conn.prepare("DELETE FROM search_fts WHERE rowid = ?1")?;
            let mut del_doc = conn.prepare("DELETE FROM search_docs WHERE doc_id = ?1")?;
            let mut ins_doc = conn.prepare(
                "INSERT INTO search_docs (vault_id, rel_path, doc_kind, etag, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut upd_doc = conn.prepare(
                "UPDATE search_docs SET doc_kind = ?1, etag = ?2, updated_at = ?3 WHERE doc_id = ?4",
            )?;
            let mut ins_fts = conn.prepare(
                "INSERT INTO search_fts (rowid, title, aliases, tags, project, path, body)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;

            // 1. Delete entries removed from disk
            for (rel_path, (doc_id, _)) in &existing {
                if !idx.notes.contains_key(rel_path) {
                    del_fts.execute(params![doc_id])?;
                    del_doc.execute(params![doc_id])?;
                }
            }

            // 2. Insert new or re-index modified entries
            for (rel_path, note) in &idx.notes {
                let etag = &note.meta.etag;
                let format_tags = |tags: &[String]| -> String {
                    tags.iter()
                        .map(|t| {
                            let clean = t.trim().trim_start_matches('#');
                            format!("#{clean}")
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                if let Some((doc_id, old_etag)) = existing.get(rel_path) {
                    if old_etag == etag {
                        continue;
                    }
                    upd_doc.execute(params![
                        &note.meta.doc_kind,
                        etag,
                        note.meta.updated_at,
                        doc_id
                    ])?;
                    del_fts.execute(params![doc_id])?;
                    let title = nfc_lower(&note.meta.title);
                    let aliases = nfc_lower(&note.meta.aliases.join(" "));
                    let tags = nfc_lower(&format_tags(&note.meta.tags));
                    let project = nfc_lower(note.meta.project.as_deref().unwrap_or(""));
                    let path_f = nfc_lower(rel_path);
                    let body = truncate_utf8(&note.body_lower, MAX_FTS_BODY_BYTES);
                    ins_fts.execute(params![doc_id, title, aliases, tags, project, path_f, body])?;
                } else {
                    ins_doc.execute(params![
                        vault_id,
                        rel_path,
                        &note.meta.doc_kind,
                        etag,
                        note.meta.updated_at,
                    ])?;
                    let doc_id = conn.last_insert_rowid();
                    let title = nfc_lower(&note.meta.title);
                    let aliases = nfc_lower(&note.meta.aliases.join(" "));
                    let tags = nfc_lower(&format_tags(&note.meta.tags));
                    let project = nfc_lower(note.meta.project.as_deref().unwrap_or(""));
                    let path_f = nfc_lower(rel_path);
                    let body = truncate_utf8(&note.body_lower, MAX_FTS_BODY_BYTES);
                    ins_fts.execute(params![doc_id, title, aliases, tags, project, path_f, body])?;
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Remove all indexed rows for a vault when the vault is unmounted.
    pub fn remove_vault(&self, vault_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<()> {
            conn.execute(
                "DELETE FROM search_fts WHERE rowid IN (SELECT doc_id FROM search_docs WHERE vault_id = ?1)",
                params![vault_id],
            )?;
            conn.execute("DELETE FROM search_docs WHERE vault_id = ?1", params![vault_id])?;
            conn.execute(
                "DELETE FROM pdf_pages_fts WHERE rowid IN (SELECT id FROM pdf_pages WHERE vault_id = ?1)",
                params![vault_id],
            )?;
            conn.execute("DELETE FROM pdf_pages WHERE vault_id = ?1", params![vault_id])?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Stage 1 FTS5 candidate recall returning `(rel_path, bm25_relevance_positive)` sorted best-first.
    /// Pass `limit: None` for full sound recall when Stage 2 applies secondary predicates.
    pub fn fts_candidates(
        &self,
        vault_id: &str,
        fts_match_expr: &str,
        limit: Option<usize>,
    ) -> Result<Vec<(String, f64)>> {
        if fts_match_expr.trim().is_empty() {
            return Ok(vec![]);
        }
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(lim) = limit {
            let mut stmt = conn.prepare(
                "SELECT d.rel_path, bm25(search_fts, 10.0, 6.0, 5.0, 4.0, 3.0, 1.0) AS rank
                 FROM search_fts
                 JOIN search_docs d ON d.doc_id = search_fts.rowid
                 WHERE d.vault_id = ?1 AND search_fts MATCH ?2
                 ORDER BY rank ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![vault_id, fts_match_expr, lim as i64], |r| {
                let path: String = r.get(0)?;
                let rank: f64 = r.get(1)?;
                Ok((path, (-rank).max(0.0)))
            })?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT d.rel_path, bm25(search_fts, 10.0, 6.0, 5.0, 4.0, 3.0, 1.0) AS rank
                 FROM search_fts
                 JOIN search_docs d ON d.doc_id = search_fts.rowid
                 WHERE d.vault_id = ?1 AND search_fts MATCH ?2
                 ORDER BY rank ASC",
            )?;
            let rows = stmt.query_map(params![vault_id, fts_match_expr], |r| {
                let path: String = r.get(0)?;
                let rank: f64 = r.get(1)?;
                Ok((path, (-rank).max(0.0)))
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Remove cached PDF page text rows when a PDF file is deleted from disk.
    pub fn remove_pdf_pages(&self, vault_id: &str, rel_path: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<()> {
            conn.execute(
                "DELETE FROM pdf_pages_fts WHERE rowid IN (SELECT id FROM pdf_pages WHERE vault_id = ?1 AND rel_path = ?2)",
                params![vault_id, rel_path],
            )?;
            conn.execute(
                "DELETE FROM pdf_pages WHERE vault_id = ?1 AND rel_path = ?2",
                params![vault_id, rel_path],
            )?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Count indexed note rows in `search_docs` for a vault (diagnostic & test helper).
    pub fn indexed_doc_count(&self, vault_id: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM search_docs WHERE vault_id = ?1",
            params![vault_id],
            |r| r.get(0),
        )?;
        Ok(cnt.max(0) as usize)
    }

    /// Check whether a PDF asset is already indexed at the exact `etag`.
    pub fn is_pdf_indexed(&self, vault_id: &str, rel_path: &str, etag: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let found: Option<String> = conn
            .query_row(
                "SELECT etag FROM pdf_pages WHERE vault_id = ?1 AND rel_path = ?2 LIMIT 1",
                params![vault_id, rel_path],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.as_deref() == Some(etag))
    }

    /// Store or refresh per-page extracted PDF text into `pdf_pages` and `pdf_pages_fts` (Phase 5 bridge).
    pub fn index_pdf_pages(
        &self,
        vault_id: &str,
        rel_path: &str,
        etag: &str,
        pages: &[(usize, String)],
    ) -> Result<usize> {
        if self.is_pdf_indexed(vault_id, rel_path, etag)? {
            return Ok(0);
        }
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<usize> {
            conn.execute(
                "DELETE FROM pdf_pages_fts WHERE rowid IN (SELECT id FROM pdf_pages WHERE vault_id = ?1 AND rel_path = ?2)",
                params![vault_id, rel_path],
            )?;
            conn.execute(
                "DELETE FROM pdf_pages WHERE vault_id = ?1 AND rel_path = ?2",
                params![vault_id, rel_path],
            )?;

            let mut ins_page = conn.prepare(
                "INSERT INTO pdf_pages (vault_id, rel_path, etag, page_num, text)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut ins_fts = conn.prepare(
                "INSERT INTO pdf_pages_fts (rowid, rel_path, text) VALUES (?1, ?2, ?3)",
            )?;
            let rel_low = nfc_lower(rel_path);
            let mut count = 0usize;
            for (page_num, raw_text) in pages {
                if *page_num == 0 {
                    continue;
                }
                let trimmed = truncate_utf8(raw_text.trim(), MAX_PDF_PAGE_BYTES);
                if trimmed.is_empty() {
                    continue;
                }
                ins_page.execute(params![vault_id, rel_path, etag, *page_num as i64, trimmed])?;
                let rowid = conn.last_insert_rowid();
                ins_fts.execute(params![rowid, &rel_low, nfc_lower(trimmed)])?;
                count += 1;
            }
            Ok(count)
        })();
        match res {
            Ok(n) => {
                conn.execute_batch("COMMIT")?;
                Ok(n)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Query indexed PDF pages via FTS5 `trigram` (when `fts_match_expr` is `Some`) or full vault scan.
    pub fn query_pdf_pages(
        &self,
        vault_id: &str,
        fts_match_expr: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PdfPageHit>> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        if let Some(expr) = fts_match_expr.filter(|s| !s.trim().is_empty()) {
            let sql = if limit.is_some() {
                "SELECT p.rel_path, p.etag, p.page_num, p.text
                 FROM pdf_pages_fts
                 JOIN pdf_pages p ON p.id = pdf_pages_fts.rowid
                 WHERE p.vault_id = ?1 AND pdf_pages_fts MATCH ?2
                 ORDER BY bm25(pdf_pages_fts, 2.0, 1.0) ASC
                 LIMIT ?3"
            } else {
                "SELECT p.rel_path, p.etag, p.page_num, p.text
                 FROM pdf_pages_fts
                 JOIN pdf_pages p ON p.id = pdf_pages_fts.rowid
                 WHERE p.vault_id = ?1 AND pdf_pages_fts MATCH ?2
                 ORDER BY bm25(pdf_pages_fts, 2.0, 1.0) ASC"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = if let Some(lim) = limit {
                stmt.query(params![vault_id, expr, lim as i64])?
            } else {
                stmt.query(params![vault_id, expr])?
            };
            while let Some(r) = rows.next()? {
                out.push(PdfPageHit {
                    rel_path: r.get(0)?,
                    etag: r.get(1)?,
                    page_num: r.get::<_, i64>(2)?.max(1) as usize,
                    text: r.get(3)?,
                });
            }
        } else {
            let sql = if limit.is_some() {
                "SELECT rel_path, etag, page_num, text
                 FROM pdf_pages
                 WHERE vault_id = ?1
                 ORDER BY rel_path ASC, page_num ASC
                 LIMIT ?2"
            } else {
                "SELECT rel_path, etag, page_num, text
                 FROM pdf_pages
                 WHERE vault_id = ?1
                 ORDER BY rel_path ASC, page_num ASC"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = if let Some(lim) = limit {
                stmt.query(params![vault_id, lim as i64])?
            } else {
                stmt.query(params![vault_id])?
            };
            while let Some(r) = rows.next()? {
                out.push(PdfPageHit {
                    rel_path: r.get(0)?,
                    etag: r.get(1)?,
                    page_num: r.get::<_, i64>(2)?.max(1) as usize,
                    text: r.get(3)?,
                });
            }
        }
        Ok(out)
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS search_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        ",
    )?;
    let ver: Option<String> = conn
        .query_row(
            "SELECT value FROM search_meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if ver.as_deref() != Some(SCHEMA_VERSION) {
        conn.execute_batch(
            "
            DROP TABLE IF EXISTS search_fts;
            DROP TABLE IF EXISTS search_docs;
            DROP TABLE IF EXISTS pdf_pages_fts;
            DROP TABLE IF EXISTS pdf_pages;

            CREATE TABLE search_docs (
                doc_id INTEGER PRIMARY KEY AUTOINCREMENT,
                vault_id TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                doc_kind TEXT NOT NULL DEFAULT 'markdown',
                etag TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                UNIQUE(vault_id, rel_path)
            );
            CREATE INDEX idx_sdocs_vault ON search_docs(vault_id);

            CREATE VIRTUAL TABLE search_fts USING fts5(
                title,
                aliases,
                tags,
                project,
                path,
                body,
                tokenize = 'trigram'
            );

            CREATE TABLE pdf_pages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                vault_id TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                etag TEXT NOT NULL,
                page_num INTEGER NOT NULL,
                text TEXT NOT NULL,
                UNIQUE(vault_id, rel_path, page_num)
            );
            CREATE INDEX idx_pdf_pages_vault_path ON pdf_pages(vault_id, rel_path);

            CREATE VIRTUAL TABLE pdf_pages_fts USING fts5(
                rel_path,
                text,
                tokenize = 'trigram'
            );
            ",
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO search_meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION],
        )?;
    }
    Ok(())
}

/// Escape a literal substring for an FTS5 `trigram` MATCH expression.
/// Returns `None` when the NFC-folded string has fewer than 3 Unicode characters (trigram minimum).
pub fn fts_trigram_term(raw: &str) -> Option<String> {
    let folded = nfc_lower(raw.trim());
    let char_count = folded.chars().count();
    if char_count < 3 {
        return None;
    }
    // Cap FTS5 prefilter slice to first 64 chars so huge phrases stay fast; Stage 2 checks full text.
    let slice: String = if char_count > 64 {
        folded.chars().take(64).collect()
    } else {
        folded
    };
    let escaped = slice.replace('"', "\"\"");
    Some(format!("\"{escaped}\""))
}
