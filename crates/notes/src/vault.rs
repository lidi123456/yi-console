//! Safe vault filesystem access, in-memory indexing, wikilink/backlink resolution, CJK search, and assets.

use crate::markdown::{
    count_checks, make_etag, make_excerpt, normalize_priority, normalize_status, parse_blocks,
    parse_doc, parse_external_links, parse_frontmatter_wikilinks, parse_inline_tags, parse_outline,
    parse_wikilinks_with_contexts, prop_aliases, prop_bool, prop_string, prop_tags,
};
use crate::types::{
    BacklinkHit, BlockSearchHit, ExternalLinkRef, FolderNode, GraphEdge, GraphNode, NoteBlock,
    NoteDetail, NoteMeta, NoteSessionLink, OutgoingUnlinkedHit, OutlinkRef, OutlineHeading,
    ProjectCount, SearchHit, TagCount, VaultConfig, VaultGraph,
};
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use anyhow::{bail, Result};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use yi_proto::{error_codes, AppError};

pub const MAX_NOTE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB safety cap for markdown files
pub const MAX_ASSET_BYTES: usize = 15 * 1024 * 1024; // 15 MiB cap for pasted/uploaded images
/// Maximum file size for streamed vault PDF/audio/video assets (50 MiB).
pub const MAX_MEDIA_ASSET_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum file size for validated SVG assets (2 MiB, rendered strictly inside `<img>`).
pub const MAX_SVG_ASSET_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum chunk size for remote relay `notes.assetChunk` reads (1 MiB, well below 4 MiB WS cap).
pub const MAX_ASSET_CHUNK_BYTES: usize = 1024 * 1024;
pub const DEFAULT_WATCH_DEBOUNCE_MS: i64 = 200;
pub const DEFAULT_WATCH_FALLBACK_INTERVAL_MS: i64 = 30_000;
pub const DEFAULT_WATCH_PROBE_INTERVAL_MS: u64 = 2_000;
const IGNORED_DIRS: &[&str] = &[".git", ".obsidian", ".trash", ".yi-notes", "node_modules"];

/// Normalize a vault-relative path using `/` separators and reject absolute or escaping paths.
pub fn normalize_rel_path(rel: &str) -> Result<String> {
    let norm = rel.trim().replace('\\', "/");
    let trimmed = norm.trim_matches('/');
    if trimmed.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            "Note path cannot be empty",
        ));
    }
    if norm.starts_with('/') || (norm.len() >= 2 && norm.as_bytes()[1] == b':') {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            format!("Absolute path is not allowed: {rel}"),
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.trim_end_matches(['.', ' ']).is_empty()
            || seg.contains(':')
            || seg.contains('\0')
        {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                format!("Invalid path segment in: {rel}"),
            ));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// Returns true if a single path segment targets a reserved vault metadata folder (`.git`, `.obsidian`, `.yi-notes`, or `.trash`),
/// handling case-insensitivity, Windows trailing dot/space normalization (e.g. `.obsidian.`), and NTFS 8.3 short aliases (e.g. `.OBSID~1`).
fn is_reserved_segment(seg: &str, allow_trash: bool) -> bool {
    let trimmed = seg.trim_end_matches(['.', ' ']);
    if trimmed.eq_ignore_ascii_case(".git")
        || trimmed.eq_ignore_ascii_case(".obsidian")
        || trimmed.eq_ignore_ascii_case(".yi-notes")
        || (!allow_trash && trimmed.eq_ignore_ascii_case(".trash"))
    {
        return true;
    }
    // Reject Windows NTFS 8.3 short-name aliases for hidden reserved directories.
    // Real NTFS strips leading dots (e.g. `OBSIDI~1`, `YI-NOT~1`, `TRASH~1`, `GIT~1`); also block dot-prefixed forms.
    if trimmed.contains('~') {
        let upper = trimmed.to_ascii_uppercase();
        let base = upper.trim_start_matches('.');
        if let Some((prefix, suffix)) = base.split_once('~') {
            let digits_only = !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit());
            if digits_only
                && (matches!(prefix, "OBSIDI" | "OBSID" | "YI-NOT" | "YI-NO" | "YINOTE" | "YINOT" | "GIT")
                    || (!allow_trash && prefix == "TRASH"))
            {
                return true;
            }
        }
    }
    false
}

/// Normalize a vault-relative Markdown note path and enforce the `.md` extension.
pub fn ensure_markdown_path(rel: &str) -> Result<String> {
    let clean = normalize_rel_path(rel)?;
    if !clean.to_ascii_lowercase().ends_with(".md") {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            format!("Note path must end with .md: {rel}"),
        ));
    }
    Ok(clean)
}

/// Normalize a vault-relative note path and allow `.md`, `.ipynb`, `.html`/`.htm`, or `.canvas`.
pub fn ensure_note_path(rel: &str) -> Result<String> {
    let clean = normalize_rel_path(rel)?;
    if !is_note_file_name(&clean) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            format!("Note path must end with .md, .ipynb, .html, or .canvas: {rel}"),
        ));
    }
    Ok(clean)
}

/// Normalize a vault-relative text-editable note path (`.md`, `.html`, or `.htm` — excludes `.ipynb`).
pub fn ensure_text_note_path(rel: &str) -> Result<String> {
    let clean = normalize_rel_path(rel)?;
    let lower = clean.to_ascii_lowercase();
    if !(lower.ends_with(".md") || lower.ends_with(".html") || lower.ends_with(".htm")) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            format!("Text note path must end with .md or .html: {rel}"),
        ));
    }
    Ok(clean)
}

/// Return true if a filename or relative path ends with `.md`, `.ipynb`, `.html`, `.htm`, or `.canvas` (ASCII case-insensitive).
pub fn is_note_file_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".ipynb")
        || lower.ends_with(".html")
        || lower.ends_with(".htm")
        || lower.ends_with(".canvas")
}

/// Maximum permitted raw file byte length for a note/notebook/HTML/canvas path.
pub fn max_bytes_for_note_path(path: &str) -> usize {
    if crate::notebook::is_notebook_path(path) {
        crate::notebook::MAX_NOTEBOOK_BYTES
    } else if crate::canvas::is_canvas_path(path) {
        crate::canvas::MAX_CANVAS_BYTES
    } else if crate::html::is_html_path(path) {
        crate::html::MAX_HTML_BYTES
    } else {
        MAX_NOTE_BYTES
    }
}

/// Strip a trailing `.md`, `.ipynb`, `.html`, `.htm`, or `.canvas` suffix (ASCII case-insensitive).
pub fn strip_note_ext(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 7 && b[b.len() - 7..].eq_ignore_ascii_case(b".canvas") {
        &path[..b.len() - 7]
    } else if b.len() >= 6 && b[b.len() - 6..].eq_ignore_ascii_case(b".ipynb") {
        &path[..b.len() - 6]
    } else if b.len() >= 5 && b[b.len() - 5..].eq_ignore_ascii_case(b".html") {
        &path[..b.len() - 5]
    } else if b.len() >= 4 && b[b.len() - 4..].eq_ignore_ascii_case(b".htm") {
        &path[..b.len() - 4]
    } else if b.len() >= 3 && b[b.len() - 3..].eq_ignore_ascii_case(b".md") {
        &path[..b.len() - 3]
    } else {
        path
    }
}

/// Atomically write `bytes` to `path` via a same-directory temporary file and rename.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("note");
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let tmp = parent.join(format!(".{fname}.tmp-{short}"));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Return true if `rel_path` ends with a supported image extension (including `.excalidraw.png`).
pub fn is_supported_image_ext(rel_path: &str) -> bool {
    let lower = rel_path.trim().to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Lexically resolve a note-relative asset reference (supporting `../` segments that stay inside the vault).
fn resolve_relative_asset_path(note_path: &str, clean_ref: &str) -> Option<String> {
    if clean_ref.starts_with('/') || (clean_ref.len() >= 2 && clean_ref.as_bytes()[1] == b':') {
        return None;
    }
    let mut stack: Vec<&str> = Vec::new();
    let note_norm = note_path.trim().replace('\\', "/");
    if let Some((dir, _)) = note_norm.rsplit_once('/') {
        for seg in dir.split('/') {
            if !seg.is_empty() && seg != "." {
                stack.push(seg);
            }
        }
    }
    for seg in clean_ref.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
        } else {
            stack.push(seg);
        }
    }
    if stack.is_empty() {
        return None;
    }
    normalize_rel_path(&stack.join("/")).ok()
}

/// Normalize an optional folder path (empty string means vault root).
pub fn normalize_folder(folder: &str) -> Result<String> {
    let t = folder.trim().replace('\\', "/");
    let t = t.trim_matches('/');
    if t.is_empty() {
        return Ok(String::new());
    }
    normalize_rel_path(t)
}

/// Sanitize a human title into a safe cross-platform filename stem (without `.md`).
pub fn sanitize_filename(title: &str) -> String {
    let mut out = String::new();
    for ch in title.trim().chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control() {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    let cleaned = out.trim().trim_matches('.').trim();
    if cleaned.is_empty() {
        "Untitled".to_string()
    } else {
        cleaned.chars().take(120).collect()
    }
}

/// Ensure `target` resolves strictly inside `vault_root` (blocks reserved folders, symlinks/dangling symlinks
/// escaping the vault or redirecting into reserved folders, and Windows drive/trailing-dot tricks).
pub fn resolve_in_vault(vault_root: &Path, rel: &str, allow_trash: bool) -> Result<PathBuf> {
    let clean = normalize_rel_path(rel)?;
    let lower_first = clean.split('/').next().unwrap_or("").trim_end_matches(['.', ' ']);
    if !allow_trash && lower_first.eq_ignore_ascii_case(".trash") {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            "Cannot access trash directly",
        ));
    }
    for seg in clean.split('/') {
        if is_reserved_segment(seg, allow_trash) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                format!("Access to reserved folder '{seg}' is forbidden"),
            ));
        }
    }
    let canon_root = std::fs::canonicalize(vault_root).map_err(|_| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "notes.vaultUnavailable",
            format!("Vault directory is not accessible: {}", vault_root.display()),
        )
    })?;
    let mut full = canon_root.clone();
    for seg in clean.split('/') {
        full.push(seg);
        // Inspect every existing prefix via symlink_metadata so dangling symlinks and in-vault symlinks
        // pointing into `.obsidian`/`.trash`/`.git` or outside the vault are caught immediately.
        if let Ok(md) = std::fs::symlink_metadata(&full) {
            if md.file_type().is_symlink() {
                let target = std::fs::canonicalize(&full).map_err(|_| {
                    AppError::forbidden("notes.pathEscape", "Path escapes vault root")
                })?;
                if !target.starts_with(&canon_root) {
                    bail!(AppError::forbidden(
                        "notes.pathEscape",
                        "Path escapes vault root",
                    ));
                }
                if let Ok(rel_target) = target.strip_prefix(&canon_root) {
                    for comp in rel_target.components() {
                        if let Component::Normal(os) = comp {
                            let s = os.to_string_lossy();
                            if is_reserved_segment(&s, allow_trash) {
                                bail!(AppError::coded(
                                    error_codes::INVALID_PARAMS,
                                    "notes.invalidPath",
                                    format!("Access to reserved folder '{s}' is forbidden"),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    // Check canonicalized deepest existing ancestor for containment and reserved-folder redirection
    let mut check = full.as_path();
    while std::fs::symlink_metadata(check).is_err() {
        match check.parent() {
            Some(p) => check = p,
            None => break,
        }
    }
    if std::fs::symlink_metadata(check).is_ok() {
        let canon_existing = std::fs::canonicalize(check).map_err(|_| {
            AppError::forbidden("notes.pathEscape", "Path escapes vault root")
        })?;
        if !canon_existing.starts_with(&canon_root) {
            bail!(AppError::forbidden(
                "notes.pathEscape",
                "Path escapes vault root",
            ));
        }
        if let Ok(rel_canon) = canon_existing.strip_prefix(&canon_root) {
            for comp in rel_canon.components() {
                if let Component::Normal(os) = comp {
                    let s = os.to_string_lossy();
                    if is_reserved_segment(&s, allow_trash) {
                        bail!(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "notes.invalidPath",
                            format!("Access to reserved folder '{s}' is forbidden"),
                        ));
                    }
                }
            }
        }
    }
    // Also reject any `..` components defensively
    for comp in full.components() {
        if matches!(comp, Component::ParentDir) {
            bail!(AppError::forbidden("notes.pathEscape", "Path escapes vault root"));
        }
    }
    Ok(full)
}

#[derive(Debug, Clone)]
pub struct IndexedNote {
    pub meta: NoteMeta,
    pub properties: Map<String, Value>,
    pub outline: Vec<OutlineHeading>,
    pub blocks: Vec<NoteBlock>,
    pub outlinks: Vec<OutlinkRef>,
    /// Precomputed `(line_snippet, paragraph_context)` aligned 1:1 with `outlinks`.
    pub outlink_contexts: Vec<(String, String)>,
    pub external_links: Vec<ExternalLinkRef>,
    /// Deduplicated local embedded media attachment targets (images, SVG, PDF, audio, video)
    pub attachments: Vec<String>,
    pub frontmatter_lines: usize,
    pub body_lower: String,
    pub title_lower: String,
    pub aliases_lower: Vec<String>,
    pub raw_len: u64,
    pub mtime_ms: i64,
}

#[derive(Debug)]
struct MentionPattern {
    display_term: String,
    target_path: String,
    target_title: String,
    ascii_word_boundary: bool,
}

#[derive(Debug)]
struct MentionAutomaton {
    ac: AhoCorasick,
    patterns: Vec<MentionPattern>,
}

#[derive(Debug, Default)]
pub struct VaultIndex {
    pub notes: HashMap<String, IndexedNote>,
    pub trash: HashMap<String, NoteMeta>,
    /// All non-hidden, non-attachment subdirectories in the vault (including empty folders).
    pub folders: BTreeSet<String>,
    pub backlinks: HashMap<String, Vec<BacklinkHit>>,
    /// Lightweight fingerprint map for external change detection: `rel_path -> (size, mtime_ns)`
    pub fingerprint: HashMap<String, (u64, i128)>,
    /// Canonical vault root directory from which this index was built (guards incremental cache reuse).
    pub canon_root: Option<PathBuf>,
    /// Precomputed O(1) lookup maps rebuilt alongside links.
    by_rel_lower: HashMap<String, String>,
    by_title_lower: HashMap<String, String>,
    by_alias_lower: HashMap<String, String>,
    by_suffix_lower: HashMap<String, String>,
    mention_ac: Option<Arc<MentionAutomaton>>,
    lookup_ready: bool,
    lookup_note_count: usize,
}

impl VaultIndex {
    /// Scan an entire vault from disk and rebuild metadata, wikilink resolution, and backlinks.
    pub fn scan(vault: &VaultConfig) -> Result<Self> {
        Self::scan_incremental(vault, None, &[])
    }

    /// Incrementally scan a vault from disk, reusing cached `IndexedNote` / trashed `NoteMeta`
    /// entries from `prev` whenever `canon_root` and `(len, mtime_ns)` are unchanged and the path
    /// is not in `force_reparse`. Always rebuilds O(1) wikilink lookup maps and backlinks.
    pub fn scan_incremental(
        vault: &VaultConfig,
        prev: Option<&VaultIndex>,
        force_reparse: &[&str],
    ) -> Result<Self> {
        let root = Path::new(&vault.root_path);
        if !root.is_dir() {
            return Ok(Self::default());
        }
        let canon_root = std::fs::canonicalize(root)?;
        let mut idx = Self::default();
        idx.canon_root = Some(canon_root.clone());
        let prev_scoped = prev.filter(|p| p.canon_root.as_deref() == Some(canon_root.as_path()));
        let force_lower: HashSet<String> = force_reparse.iter().map(|p| nfc_lower(p)).collect();
        walk_vault_dir(
            &canon_root,
            &canon_root,
            &vault.id,
            &vault.attachment_folder,
            false,
            prev_scoped,
            &force_lower,
            &mut idx,
        )?;
        let trash_dir = canon_root.join(".trash");
        if trash_dir.is_dir() {
            walk_vault_dir(
                &canon_root,
                &trash_dir,
                &vault.id,
                &vault.attachment_folder,
                true,
                prev_scoped,
                &force_lower,
                &mut idx,
            )?;
        }
        idx.rebuild_links();
        Ok(idx)
    }

    /// Re-scan lightweight filesystem metadata only to check whether external changes happened.
    pub fn disk_fingerprint(vault: &VaultConfig) -> HashMap<String, (u64, i128)> {
        let mut fp = HashMap::new();
        let root = Path::new(&vault.root_path);
        let Ok(canon_root) = std::fs::canonicalize(root) else {
            return fp;
        };
        walk_fingerprint(&canon_root, &canon_root, &vault.attachment_folder, false, &mut fp);
        let trash_dir = canon_root.join(".trash");
        if trash_dir.is_dir() {
            walk_fingerprint(&canon_root, &trash_dir, &vault.attachment_folder, true, &mut fp);
        }
        fp
    }

    /// Rebuild precomputed O(1) wikilink lookup maps and Aho-Corasick mention automaton from `self.notes`.
    pub fn rebuild_lookup_maps(&mut self) {
        self.by_rel_lower.clear();
        self.by_title_lower.clear();
        self.by_alias_lower.clear();
        self.by_suffix_lower.clear();
        self.by_rel_lower.reserve(self.notes.len());
        self.by_title_lower.reserve(self.notes.len());

        // Sort keys once so case/NFC collisions pick a deterministic canonical key.
        let mut keys: Vec<&String> = self.notes.keys().collect();
        keys.sort();

        // Collect deduplicated mention terms: term_lower -> (is_title, rank, MentionPattern)
        let mut mention_terms: HashMap<String, (bool, (usize, usize, String), MentionPattern)> =
            HashMap::new();

        for k in keys {
            let k_low = nfc_lower(k);
            self.by_rel_lower
                .entry(k_low.clone())
                .or_insert_with(|| k.clone());

            if let Some(note) = self.notes.get(k) {
                let k_rank = (k.matches('/').count(), k.len(), k.as_str());
                if let Some(existing) = self.by_title_lower.get_mut(&note.title_lower) {
                    let better =
                        k_rank < (existing.matches('/').count(), existing.len(), existing.as_str());
                    if better {
                        *existing = k.clone();
                    }
                } else {
                    self.by_title_lower
                        .insert(note.title_lower.clone(), k.clone());
                }

                if note.title_lower.chars().count() >= 2 {
                    let rank_owned = (k.matches('/').count(), k.len(), k.clone());
                    let cand = MentionPattern {
                        display_term: note.meta.title.clone(),
                        target_path: k.clone(),
                        target_title: note.meta.title.clone(),
                        ascii_word_boundary: note.title_lower.is_ascii(),
                    };
                    match mention_terms.get(&note.title_lower) {
                        Some((existing_is_title, existing_rank, _))
                            if *existing_is_title && *existing_rank <= rank_owned => {}
                        _ => {
                            mention_terms
                                .insert(note.title_lower.clone(), (true, rank_owned, cand));
                        }
                    }
                }

                for (alias_raw, alias_low) in note.meta.aliases.iter().zip(note.aliases_lower.iter())
                {
                    if alias_low.is_empty() {
                        continue;
                    }
                    if let Some(existing) = self.by_alias_lower.get_mut(alias_low) {
                        let better = k_rank
                            < (existing.matches('/').count(), existing.len(), existing.as_str());
                        if better {
                            *existing = k.clone();
                        }
                    } else {
                        self.by_alias_lower.insert(alias_low.clone(), k.clone());
                    }

                    if alias_low.chars().count() >= 2 {
                        let rank_owned = (k.matches('/').count(), k.len(), k.clone());
                        let cand = MentionPattern {
                            display_term: alias_raw.clone(),
                            target_path: k.clone(),
                            target_title: note.meta.title.clone(),
                            ascii_word_boundary: alias_low.is_ascii(),
                        };
                        match mention_terms.get(alias_low) {
                            Some((true, _, _)) => {}
                            Some((false, existing_rank, _)) if *existing_rank <= rank_owned => {}
                            _ => {
                                mention_terms
                                    .insert(alias_low.clone(), (false, rank_owned, cand));
                            }
                        }
                    }
                }
            }

            // Index every proper `/`-delimited suffix of `k_low` (e.g. `a/b/c.md` -> `b/c.md`, `c.md`)
            // selecting the shortest path by `(len, path)` to match exact suffix tie-breaking.
            for (slash_pos, _) in k_low.match_indices('/') {
                let suffix = &k_low[slash_pos + 1..];
                if suffix.is_empty() {
                    continue;
                }
                if let Some(existing) = self.by_suffix_lower.get_mut(suffix) {
                    let better = (k.len(), k.as_str()) < (existing.len(), existing.as_str());
                    if better {
                        *existing = k.clone();
                    }
                } else {
                    self.by_suffix_lower.insert(suffix.to_string(), k.clone());
                }
            }
        }

        // Build single-pass Aho-Corasick automaton for fast O(L) outgoing unlinked mentions
        if mention_terms.is_empty() {
            self.mention_ac = None;
        } else {
            let mut entries: Vec<(String, MentionPattern)> = mention_terms
                .into_iter()
                .map(|(term, (_, _, pat))| (term, pat))
                .collect();
            entries.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.0.cmp(&b.0)));
            let needles: Vec<&str> = entries.iter().map(|(t, _)| t.as_str()).collect();
            self.mention_ac = AhoCorasickBuilder::new()
                .match_kind(MatchKind::LeftmostLongest)
                .build(needles)
                .ok()
                .map(|ac| {
                    Arc::new(MentionAutomaton {
                        ac,
                        patterns: entries.into_iter().map(|(_, p)| p).collect(),
                    })
                });
        }

        self.lookup_ready = true;
        self.lookup_note_count = self.notes.len();
    }

    /// Resolve a `[[target]]` reference using Obsidian's shortest-name + path + alias convention
    /// across `.md` notes, `.ipynb` notebooks, and `.html`/`.htm` artifacts.
    pub fn resolve_wikilink(&self, target: &str) -> Option<String> {
        let clean = target.trim().replace('\\', "/");
        let clean = clean.trim_matches('/');
        if clean.is_empty() {
            return None;
        }
        let lower_clean = clean.to_ascii_lowercase();
        let candidates: Vec<String> = if is_note_file_name(&lower_clean) {
            vec![clean.to_string()]
        } else {
            vec![
                format!("{clean}.md"),
                format!("{clean}.ipynb"),
                format!("{clean}.html"),
                format!("{clean}.htm"),
                format!("{clean}.canvas"),
            ]
        };
        let use_maps = self.lookup_ready && self.lookup_note_count == self.notes.len();

        // 1. Exact relative path match
        for cand in &candidates {
            if self.notes.contains_key(cand) {
                return Some(cand.clone());
            }
            let cand_low = nfc_lower(cand);
            if use_maps {
                if let Some(k) = self.by_rel_lower.get(&cand_low) {
                    return Some(k.clone());
                }
            } else if let Some((k, _)) = self.notes.iter().find(|(k, _)| nfc_lower(k) == cand_low) {
                return Some(k.clone());
            }
        }
        // 2. Basename (title) match if target has no slash, preferring shortest path
        if !clean.contains('/') {
            let target_stem = nfc_lower(strip_note_ext(clean));
            if use_maps {
                if let Some(k) = self.by_title_lower.get(&target_stem) {
                    return Some(k.clone());
                }
            } else {
                let mut matches: Vec<&String> = self
                    .notes
                    .iter()
                    .filter(|(_, n)| n.title_lower == target_stem)
                    .map(|(k, _)| k)
                    .collect();
                matches.sort_by_key(|p| (p.matches('/').count(), p.len(), (*p).clone()));
                if let Some(first) = matches.first() {
                    return Some((*first).clone());
                }
            }
        }
        // 3. Frontmatter alias match (supports aliases with `/` such as `CI/CD` or `UI/UX`)
        let alias_key = nfc_lower(clean);
        if use_maps {
            if let Some(k) = self.by_alias_lower.get(&alias_key) {
                return Some(k.clone());
            }
        } else {
            let mut alias_matches: Vec<&String> = self
                .notes
                .iter()
                .filter(|(_, n)| n.aliases_lower.iter().any(|a| a == &alias_key))
                .map(|(k, _)| k)
                .collect();
            alias_matches.sort_by_key(|p| (p.matches('/').count(), p.len(), (*p).clone()));
            if let Some(first) = alias_matches.first() {
                return Some((*first).clone());
            }
        }
        // 4. Suffix path match (e.g. `Specs/Auth` matches `yi-console/Specs/Auth.md` or `.ipynb`)
        for cand in &candidates {
            let cand_low = nfc_lower(cand);
            if use_maps {
                if let Some(k) = self.by_suffix_lower.get(&cand_low) {
                    return Some(k.clone());
                }
            } else {
                let suffix = format!("/{cand_low}");
                let mut suffix_matches: Vec<&String> = self
                    .notes
                    .keys()
                    .filter(|k| nfc_lower(k).ends_with(&suffix))
                    .collect();
                suffix_matches.sort_by_key(|p| (p.len(), (*p).clone()));
                if let Some(first) = suffix_matches.first() {
                    return Some((*first).clone());
                }
            }
        }
        None
    }

    pub fn rebuild_links(&mut self) {
        self.rebuild_lookup_maps();
        // Resolve every note's outlinks first
        let keys: Vec<String> = self.notes.keys().cloned().collect();
        let mut resolved_map: HashMap<String, Vec<Option<String>>> = HashMap::new();
        for k in &keys {
            if let Some(note) = self.notes.get(k) {
                let res: Vec<Option<String>> = note
                    .outlinks
                    .iter()
                    .map(|l| self.resolve_wikilink(&l.target))
                    .collect();
                resolved_map.insert(k.clone(), res);
            }
        }
        let mut backlinks: HashMap<String, Vec<BacklinkHit>> = HashMap::new();
        for k in &keys {
            let Some(note) = self.notes.get_mut(k) else { continue };
            let resolved_list = resolved_map.remove(k).unwrap_or_default();
            let source_title = note.meta.title.clone();
            let source_excerpt = note.meta.excerpt.clone();
            let contexts = note.outlink_contexts.clone();
            for ((idx, link), target_path) in note
                .outlinks
                .iter_mut()
                .enumerate()
                .zip(resolved_list.into_iter())
            {
                link.resolved_path = target_path.clone();
                if let Some(tp) = target_path {
                    if tp != *k {
                        let (line_snip, para_ctx) = contexts
                            .get(idx)
                            .cloned()
                            .unwrap_or_else(|| (String::new(), String::new()));
                        let snippet = if !line_snip.is_empty() {
                            line_snip
                        } else if !source_excerpt.is_empty() {
                            source_excerpt.clone()
                        } else {
                            link.raw.clone()
                        };
                        let context = if !para_ctx.is_empty() {
                            Some(para_ctx)
                        } else {
                            None
                        };
                        backlinks.entry(tp).or_default().push(BacklinkHit {
                            source_path: k.clone(),
                            source_title: source_title.clone(),
                            line: link.line,
                            snippet,
                            context,
                            is_embed: link.is_embed,
                            in_frontmatter: link.in_frontmatter,
                            heading: link.heading.clone(),
                            block_id: link.block_id.clone(),
                            matched_term: None,
                        });
                    }
                }
            }
        }
        for hits in backlinks.values_mut() {
            hits.sort_by(|a, b| a.source_path.cmp(&b.source_path).then(a.line.cmp(&b.line)));
        }
        self.backlinks = backlinks;
    }

    /// Build a hierarchical folder tree with recursive note counts (including empty user folders).
    pub fn folder_tree(&self) -> Vec<FolderNode> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for folder in &self.folders {
            let mut acc = String::new();
            for seg in folder.split('/') {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(seg);
                counts.entry(acc.clone()).or_insert(0);
            }
        }
        for note in self.notes.values() {
            if note.meta.folder.is_empty() {
                continue;
            }
            let mut acc = String::new();
            for seg in note.meta.folder.split('/') {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(seg);
                *counts.entry(acc.clone()).or_default() += 1;
            }
        }
        build_folder_children("", &counts)
    }

    pub fn tag_counts(&self) -> Vec<TagCount> {
        let mut map: BTreeMap<String, usize> = BTreeMap::new();
        for n in self.notes.values() {
            for t in &n.meta.tags {
                *map.entry(t.clone()).or_default() += 1;
            }
        }
        let mut list: Vec<TagCount> = map
            .into_iter()
            .map(|(tag, count)| TagCount { tag, count })
            .collect();
        list.sort_by(|a, b| b.count.cmp(&a.count).then(a.tag.cmp(&b.tag)));
        list
    }

    pub fn project_counts(&self) -> Vec<ProjectCount> {
        let mut map: BTreeMap<String, usize> = BTreeMap::new();
        for n in self.notes.values() {
            if let Some(p) = &n.meta.project {
                *map.entry(p.clone()).or_default() += 1;
            }
        }
        let mut list: Vec<ProjectCount> = map
            .into_iter()
            .map(|(project, count)| ProjectCount { project, count })
            .collect();
        list.sort_by(|a, b| b.count.cmp(&a.count).then(a.project.cmp(&b.project)));
        list
    }

    /// Weighted CJK bigram + ASCII token search across titles, tags, properties, and body.
    pub fn search(
        &self,
        query: &str,
        sessions_by_path: &HashMap<String, Vec<NoteSessionLink>>,
        limit: usize,
    ) -> Vec<SearchHit> {
        let q = query.trim();
        if q.is_empty() {
            return vec![];
        }
        let q_low = nfc_lower(q);
        let tokens = tokenize_query(&q_low);
        let mut hits = Vec::new();
        for (path, note) in &self.notes {
            let mut score: i64 = 0;
            if note.title_lower == q_low {
                score += 120;
            } else if note.title_lower.contains(&q_low) {
                score += 70;
            }
            if note.aliases_lower.iter().any(|a| a == &q_low) {
                score += 95;
            } else if note.aliases_lower.iter().any(|a| a.contains(&q_low)) {
                score += 55;
            }
            if nfc_lower(path).contains(&q_low) {
                score += 40;
            }
            if note.meta.tags.iter().any(|t| nfc_lower(t).contains(&q_low)) {
                score += 45;
            }
            if note
                .meta
                .project
                .as_ref()
                .is_some_and(|p| nfc_lower(p).contains(&q_low))
            {
                score += 35;
            }
            if note.body_lower.contains(&q_low) {
                score += 25;
            }
            for tok in &tokens {
                if note.title_lower.contains(tok) {
                    score += 16;
                }
                if note.aliases_lower.iter().any(|a| a.contains(tok)) {
                    score += 14;
                }
                if note.meta.tags.iter().any(|t| nfc_lower(t).contains(tok)) {
                    score += 12;
                }
                if note.body_lower.contains(tok) {
                    score += 5;
                }
            }
            if score > 0 {
                let mut meta = note.meta.clone();
                if let Some(links) = sessions_by_path.get(path) {
                    meta.sessions = links.clone();
                }
                let snippet = build_match_snippet(&note.body_lower, &note.meta.excerpt, &q_low, &tokens);
                hits.push(SearchHit {
                    meta,
                    score,
                    snippet,
                    matches: vec![],
                    match_count: 0,
                });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then(b.meta.updated_at.cmp(&a.meta.updated_at))
        });
        hits.truncate(limit.max(1));
        hits
    }

    fn canonical_note_key<'a>(&'a self, rel_path: &str) -> Option<&'a str> {
        if let Some((k, _)) = self.notes.get_key_value(rel_path) {
            return Some(k.as_str());
        }
        let target_low = nfc_lower(rel_path);
        if self.lookup_ready && self.lookup_note_count == self.notes.len() {
            return self.by_rel_lower.get(&target_low).map(String::as_str);
        }
        self.notes
            .keys()
            .find(|k| nfc_lower(k) == target_low)
            .map(String::as_str)
    }

    fn backlinks_for_path(&self, target_path: &str) -> Option<&Vec<BacklinkHit>> {
        self.backlinks.get(target_path).or_else(|| {
            self.canonical_note_key(target_path)
                .and_then(|canon| self.backlinks.get(canon))
        })
    }

    pub fn detail(
        &self,
        vault: &VaultConfig,
        rel_path: &str,
        sessions: Vec<NoteSessionLink>,
    ) -> Result<NoteDetail> {
        self.detail_with_options(
            vault,
            rel_path,
            sessions,
            Some(crate::notebook::INLINE_OUTPUT_THRESHOLD),
        )
    }

    pub fn detail_with_options(
        &self,
        vault: &VaultConfig,
        rel_path: &str,
        sessions: Vec<NoteSessionLink>,
        max_inline_output_bytes: Option<usize>,
    ) -> Result<NoteDetail> {
        self.detail_with_opts(vault, rel_path, sessions, max_inline_output_bytes, true)
    }

    pub fn detail_with_opts(
        &self,
        vault: &VaultConfig,
        rel_path: &str,
        sessions: Vec<NoteSessionLink>,
        max_inline_output_bytes: Option<usize>,
        include_unlinked_mentions: bool,
    ) -> Result<NoteDetail> {
        let clean = ensure_note_path(rel_path)?;
        let is_nb = crate::notebook::is_notebook_path(&clean);
        let is_canvas = crate::canvas::is_canvas_path(&clean);
        let max_bytes = max_bytes_for_note_path(&clean);
        let full = resolve_in_vault(Path::new(&vault.root_path), &clean, false)?;
        let md = std::fs::metadata(&full).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {clean}"),
            )
        })?;
        if !md.is_file() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {clean}"),
            ));
        }
        if md.len() as usize > max_bytes {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                if is_nb { "notes.notebookTooLarge" } else { "notes.tooLarge" },
                if is_nb {
                    "Notebook exceeds 20 MiB size limit"
                } else if is_canvas {
                    "Canvas exceeds 5 MiB size limit"
                } else {
                    "Note exceeds 2 MiB size limit"
                },
            ));
        }
        let bytes = std::fs::read(&full).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {clean}"),
            )
        })?;
        let raw = String::from_utf8_lossy(&bytes).to_string();
        let indexed = index_note_from_raw(&vault.id, &clean, &raw, &md, false);
        Ok(self.build_detail_from_indexed(
            &clean,
            raw,
            indexed,
            sessions,
            max_inline_output_bytes,
            include_unlinked_mentions,
        ))
    }

    /// Build a synthetic `NoteDetail` from in-memory raw content (used to preview staged `create` proposals
    /// before the file exists on disk).
    pub fn synthetic_detail(
        &self,
        vault_id: &str,
        rel_path: &str,
        raw: &str,
        created_at: i64,
        sessions: Vec<NoteSessionLink>,
        max_inline_output_bytes: Option<usize>,
    ) -> Result<NoteDetail> {
        let clean = ensure_note_path(rel_path)?;
        let indexed = if crate::notebook::is_notebook_path(&clean) {
            crate::notebook::index_notebook_from_raw_with_times(
                vault_id,
                &clean,
                raw,
                raw.len() as u64,
                created_at,
                created_at,
                false,
            )
        } else if crate::html::is_html_path(&clean) {
            crate::html::index_html_from_raw_with_times(
                vault_id,
                &clean,
                raw,
                raw.len() as u64,
                created_at,
                created_at,
                false,
            )
        } else if crate::canvas::is_canvas_path(&clean) {
            crate::canvas::index_canvas_from_raw_with_times(
                vault_id,
                &clean,
                raw,
                raw.len() as u64,
                created_at,
                created_at,
                false,
            )
        } else {
            index_from_raw_with_times(
                vault_id,
                &clean,
                raw,
                raw.len() as u64,
                created_at,
                created_at,
                false,
            )
        };
        Ok(self.build_detail_from_indexed(
            &clean,
            raw.to_string(),
            indexed,
            sessions,
            max_inline_output_bytes,
            false,
        ))
    }

    fn build_detail_from_indexed(
        &self,
        clean: &str,
        raw: String,
        indexed: IndexedNote,
        sessions: Vec<NoteSessionLink>,
        max_inline_output_bytes: Option<usize>,
        include_unlinked_mentions: bool,
    ) -> NoteDetail {
        let is_nb = crate::notebook::is_notebook_path(clean);
        let mut meta = indexed.meta;
        meta.sessions = sessions;
        let mut outlinks = indexed.outlinks;
        for l in &mut outlinks {
            l.resolved_path = self.resolve_wikilink(&l.target);
        }
        let index_key = self.canonical_note_key(clean).unwrap_or(clean);
        let backlinks = self
            .backlinks_for_path(index_key)
            .cloned()
            .unwrap_or_default();
        let unlinked_mentions = if include_unlinked_mentions {
            self.unlinked_mentions(index_key, &meta.title)
        } else {
            Vec::new()
        };

        if is_nb {
            let threshold =
                max_inline_output_bytes.unwrap_or(crate::notebook::INLINE_OUTPUT_THRESHOLD);
            let skinny = if threshold == 0 {
                raw
            } else {
                crate::notebook::detach_large_outputs(&raw, threshold)
                    .map(|(s, _)| s)
                    .unwrap_or(raw)
            };
            NoteDetail {
                meta,
                raw: skinny,
                body: String::new(),
                properties: indexed.properties,
                outline: indexed.outline,
                blocks: indexed.blocks,
                outlinks,
                backlinks,
                unlinked_mentions,
                external_links: indexed.external_links,
                frontmatter_lines: 0,
            }
        } else if crate::html::is_html_path(clean) || crate::canvas::is_canvas_path(clean) {
            NoteDetail {
                meta,
                raw,
                body: String::new(),
                properties: indexed.properties,
                outline: indexed.outline,
                blocks: indexed.blocks,
                outlinks,
                backlinks,
                unlinked_mentions,
                external_links: indexed.external_links,
                frontmatter_lines: 0,
            }
        } else {
            let doc = parse_doc(&raw);
            NoteDetail {
                meta,
                raw,
                body: doc.body,
                properties: doc.properties,
                outline: indexed.outline,
                blocks: indexed.blocks,
                outlinks,
                backlinks,
                unlinked_mentions,
                external_links: indexed.external_links,
                frontmatter_lines: doc.frontmatter_lines,
            }
        }
    }

    /// Return backlinks for `target_path` (normalized across NFC/NFD variants).
    pub fn get_backlinks(&self, target_path: &str) -> Vec<BacklinkHit> {
        self.backlinks_for_path(target_path)
            .cloned()
            .unwrap_or_default()
    }

    /// Find notes mentioning `target_title` or any of its frontmatter `aliases` in plain prose
    /// (outside code fences and `[[...]]` links) that do not already link to `target_path`.
    pub fn unlinked_mentions(&self, target_path: &str, target_title: &str) -> Vec<BacklinkHit> {
        let mut terms: Vec<(String, String, bool)> = Vec::new();
        let mut push_term = |raw: &str| {
            let trimmed = raw.trim();
            let low = nfc_lower(trimmed);
            if low.chars().count() >= 2 && !terms.iter().any(|(l, _, _)| l == &low) {
                let is_ascii = low.is_ascii();
                terms.push((low, trimmed.to_string(), is_ascii));
            }
        };
        push_term(target_title);
        if let Some(canon) = self.canonical_note_key(target_path) {
            if let Some(n) = self.notes.get(canon) {
                for alias in &n.meta.aliases {
                    push_term(alias);
                }
            }
        }
        if terms.is_empty() {
            return vec![];
        }
        let target_low = nfc_lower(target_path);
        let linked_sources: HashSet<String> = self
            .backlinks_for_path(target_path)
            .map(|list| list.iter().map(|b| nfc_lower(&b.source_path)).collect())
            .unwrap_or_default();
        let mut out = Vec::new();
        for (src_path, note) in &self.notes {
            if note.meta.doc_kind != "markdown" {
                continue;
            }
            let src_low = nfc_lower(src_path);
            if src_low == target_low || linked_sources.contains(&src_low) {
                continue;
            }
            if !terms.iter().any(|(needle, _, _)| note.body_lower.contains(needle)) {
                continue;
            }
            let mut in_fence = false;
            'lines: for (idx, line) in note.body_lower.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                    in_fence = !in_fence;
                    continue;
                }
                if in_fence {
                    continue;
                }
                for (needle, display_term, is_ascii) in &terms {
                    if let Some(pos) = find_plain_mention(line, needle, *is_ascii) {
                        let chars: Vec<(usize, char)> = line.char_indices().collect();
                        let ci = chars.iter().position(|(b, _)| *b >= pos).unwrap_or(0);
                        let start = ci.saturating_sub(24);
                        let end = (ci + needle.chars().count() + 56).min(chars.len());
                        let slice: String = chars[start..end].iter().map(|(_, c)| *c).collect();
                        let snippet = format!(
                            "{}{}{}",
                            if start > 0 { "..." } else { "" },
                            slice.trim(),
                            if end < chars.len() { "..." } else { "" }
                        );
                        out.push(BacklinkHit {
                            source_path: src_path.clone(),
                            source_title: note.meta.title.clone(),
                            line: note.frontmatter_lines + idx + 1,
                            snippet: snippet.clone(),
                            context: Some(snippet),
                            is_embed: false,
                            in_frontmatter: false,
                            heading: None,
                            block_id: None,
                            matched_term: Some(display_term.clone()),
                        });
                        break 'lines;
                    }
                }
            }
            if out.len() >= 30 {
                break;
            }
        }
        out.sort_by(|a, b| a.source_title.cmp(&b.source_title));
        out
    }

    /// Find other notes whose title or alias appears unlinked in `source_body` using a single-pass
    /// O(L) Aho-Corasick scan (skipping code fences, inline code, existing links, self, and already-linked targets).
    pub fn outgoing_unlinked_mentions(
        &self,
        source_path: &str,
        source_body: &str,
        frontmatter_lines: usize,
    ) -> Vec<OutgoingUnlinkedHit> {
        let Some(automaton) = &self.mention_ac else {
            return vec![];
        };
        let src_low = nfc_lower(source_path);
        let mut already_linked: HashSet<String> = HashSet::new();
        already_linked.insert(src_low);
        if let Some(canon) = self.canonical_note_key(source_path) {
            if let Some(note) = self.notes.get(canon) {
                for l in &note.outlinks {
                    if let Some(rp) = &l.resolved_path {
                        already_linked.insert(nfc_lower(rp));
                    }
                }
            }
        }

        let mut seen_targets: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        let mut in_fence = false;

        for (idx, orig_line) in source_body.lines().enumerate() {
            let trimmed = orig_line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence || trimmed.is_empty() {
                continue;
            }
            let line_low = nfc_lower(orig_line);
            let masked = build_line_mask(&line_low);
            let bytes = line_low.as_bytes();

            for mat in automaton.ac.find_iter(&line_low) {
                let start = mat.start();
                let end = mat.end();
                if end > masked.len() || masked[start..end].iter().any(|&b| b) {
                    continue;
                }
                let pat = &automaton.patterns[mat.pattern().as_usize()];
                let target_low = nfc_lower(&pat.target_path);
                if already_linked.contains(&target_low) || seen_targets.contains(&target_low) {
                    continue;
                }
                if pat.ascii_word_boundary {
                    let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
                    let right_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
                    if !left_ok || !right_ok {
                        continue;
                    }
                }
                seen_targets.insert(target_low);
                let orig_trim = orig_line.trim_end_matches('\r').trim();
                let mut snippet: String = orig_trim.chars().take(140).collect();
                if orig_trim.chars().count() > 140 {
                    snippet.push_str("...");
                }
                out.push(OutgoingUnlinkedHit {
                    target_path: pat.target_path.clone(),
                    target_title: pat.target_title.clone(),
                    matched_term: pat.display_term.clone(),
                    line: frontmatter_lines + idx + 1,
                    snippet,
                });
                if out.len() >= 40 {
                    return out;
                }
            }
        }
        out
    }

    /// Search vault-wide `^block-id` anchors by query (matching block ID, preview, or note title) for `[[^^`.
    pub fn search_blocks(&self, query: &str, limit: usize) -> Vec<BlockSearchHit> {
        let q_low = nfc_lower(query.trim());
        let cap = limit.clamp(1, 80);
        let mut hits: Vec<(i64, BlockSearchHit)> = Vec::new();
        for (path, note) in &self.notes {
            for b in &note.blocks {
                let id_low = b.id.to_ascii_lowercase();
                let prev_low = nfc_lower(&b.preview);
                let score = if q_low.is_empty() {
                    10
                } else if id_low == q_low {
                    100
                } else if id_low.contains(&q_low) {
                    70
                } else if prev_low.contains(&q_low) {
                    45
                } else if note.title_lower.contains(&q_low) {
                    30
                } else {
                    0
                };
                if score > 0 {
                    hits.push((
                        score,
                        BlockSearchHit {
                            path: path.clone(),
                            title: note.meta.title.clone(),
                            folder: note.meta.folder.clone(),
                            block_id: b.id.clone(),
                            line: b.end_line,
                            preview: b.preview.clone(),
                        },
                    ));
                }
            }
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(a.1.title.cmp(&b.1.title))
                .then(a.1.line.cmp(&b.1.line))
        });
        hits.truncate(cap);
        hits.into_iter().map(|(_, h)| h).collect()
    }

    /// Build either a full-vault or local N-hop note relation graph (backward-compatible default API).
    pub fn graph(&self, focus_path: Option<&str>, depth: usize) -> VaultGraph {
        let opts = GraphOptions {
            focus_path: focus_path.map(str::to_string),
            depth,
            ..GraphOptions::default()
        };
        self.graph_with_options(&opts, &HashMap::new())
    }

    /// Build a configurable full-vault (up to 5,000 nodes) or local 1..3-hop relation graph.
    /// Supports directional traversal (`both`/`in`/`out`), compact index-pair edges (`compact: true`),
    /// Search Pro `allowed_paths` filtering, orphan toggling, unresolved ghost links, media attachments,
    /// linked AI sessions, and YAML `created` timestamps for timelapse playback.
    pub fn graph_with_options(
        &self,
        opts: &GraphOptions,
        sessions_by_path: &HashMap<String, Vec<NoteSessionLink>>,
    ) -> VaultGraph {
        let total_notes = self.notes.len();
        let focus = opts
            .focus_path
            .as_deref()
            .filter(|p| self.notes.contains_key(*p));

        let note_allowed = |p: &str| -> bool {
            if focus == Some(p) {
                return true;
            }
            match &opts.allowed_paths {
                Some(set) => set.contains(p),
                None => true,
            }
        };

        let mut out_adj: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut in_adj: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut note_edges: BTreeSet<(String, String)> = BTreeSet::new();

        for (src, note) in &self.notes {
            if !note_allowed(src) {
                continue;
            }
            for link in &note.outlinks {
                if let Some(dst) = link
                    .resolved_path
                    .as_ref()
                    .filter(|d| *d != src && self.notes.contains_key(*d) && note_allowed(d))
                {
                    out_adj.entry(src.as_str()).or_default().push(dst.as_str());
                    in_adj.entry(dst.as_str()).or_default().push(src.as_str());
                    note_edges.insert((src.clone(), dst.clone()));
                }
            }
        }

        let max_nodes = if focus.is_some() {
            opts.max_nodes.clamp(1, 500)
        } else {
            opts.max_nodes.clamp(1, 5000)
        };

        let mut truncated = false;
        let max_depth = opts.depth.clamp(1, 3);
        let mut local_dist: HashMap<String, usize> = HashMap::new();
        let included_notes: BTreeSet<String> = if let Some(fp) = focus {
            let mut visited: BTreeSet<String> = BTreeSet::new();
            let mut q: VecDeque<(&str, usize)> = VecDeque::new();
            visited.insert(fp.to_string());
            local_dist.insert(fp.to_string(), 0);
            q.push_back((fp, 0));
            while let Some((cur, d)) = q.pop_front() {
                if d >= max_depth {
                    continue;
                }
                let mut nexts: Vec<&str> = Vec::new();
                if matches!(opts.direction, GraphDirection::Both | GraphDirection::Outgoing) {
                    if let Some(list) = out_adj.get(cur) {
                        nexts.extend(list.iter().copied());
                    }
                }
                if matches!(opts.direction, GraphDirection::Both | GraphDirection::Incoming) {
                    if let Some(list) = in_adj.get(cur) {
                        nexts.extend(list.iter().copied());
                    }
                }
                for nb in nexts {
                    if visited.len() >= max_nodes {
                        truncated = true;
                        break;
                    }
                    if visited.insert(nb.to_string()) {
                        local_dist.insert(nb.to_string(), d + 1);
                        q.push_back((nb, d + 1));
                    }
                }
            }
            visited
        } else {
            let mut ranked: Vec<(&String, usize, i64)> = self
                .notes
                .iter()
                .filter(|(p, _)| note_allowed(p))
                .map(|(p, n)| {
                    let mut deg = out_adj.get(p.as_str()).map_or(0, |v| v.len())
                        + in_adj.get(p.as_str()).map_or(0, |v| v.len());
                    if opts.include_unresolved {
                        deg += n
                            .outlinks
                            .iter()
                            .filter(|l| {
                                let pt = l.target.split('#').next().unwrap_or(&l.target).trim();
                                !pt.is_empty() && !is_supported_media_ext(pt) && l.resolved_path.is_none()
                            })
                            .count();
                    }
                    if opts.include_attachments {
                        deg += n.attachments.len();
                    }
                    if opts.include_sessions {
                        deg += sessions_by_path
                            .get(p)
                            .map_or(0, |list| list.iter().filter(|s| s.role != "copilot").count());
                    }
                    (p, deg, n.meta.updated_at)
                })
                .filter(|(_, deg, _)| opts.include_orphans || *deg > 0)
                .collect();
            if ranked.len() > max_nodes {
                truncated = true;
            }
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(b.0)));
            ranked
                .into_iter()
                .take(max_nodes)
                .map(|(p, _, _)| p.clone())
                .collect()
        };

        // Collect active edges (honoring local directional filter) and optional extra nodes
        let mut all_edges: BTreeSet<(String, String)> = BTreeSet::new();
        for (s, t) in &note_edges {
            if included_notes.contains(s) && included_notes.contains(t) {
                let keep = if focus.is_some() {
                    match opts.direction {
                        GraphDirection::Both => true,
                        GraphDirection::Outgoing => local_dist
                            .get(s.as_str())
                            .zip(local_dist.get(t.as_str()))
                            .is_some_and(|(&ds, &dt)| ds < max_depth && dt >= ds),
                        GraphDirection::Incoming => local_dist
                            .get(s.as_str())
                            .zip(local_dist.get(t.as_str()))
                            .is_some_and(|(&ds, &dt)| dt < max_depth && ds >= dt),
                    }
                } else {
                    true
                };
                if keep {
                    all_edges.insert((s.clone(), t.clone()));
                }
            }
        }

        let mut extra_nodes: HashMap<String, GraphNode> = HashMap::new();
        let extra_budget = max_nodes.saturating_sub(included_notes.len());
        let allow_outgoing_extras =
            !(focus.is_some() && opts.direction == GraphDirection::Incoming);

        if allow_outgoing_extras && (opts.include_unresolved || opts.include_attachments) {
            for src_path in &included_notes {
                let Some(note) = self.notes.get(src_path) else {
                    continue;
                };
                let src_created = preferred_note_created_ms(note);
                for link in &note.outlinks {
                    let page_target = link
                        .target
                        .split('#')
                        .next()
                        .unwrap_or(&link.target)
                        .trim();
                    if page_target.is_empty() {
                        continue;
                    }
                    let is_media = is_supported_media_ext(page_target);
                    if is_media && opts.include_attachments {
                        let key = format!("attachment:{}", nfc_lower(page_target));
                        if extra_nodes.len() < extra_budget || extra_nodes.contains_key(&key) {
                            let label = page_target
                                .rsplit('/')
                                .next()
                                .unwrap_or(page_target)
                                .to_string();
                            extra_nodes
                                .entry(key.clone())
                                .and_modify(|n| n.created_at = n.created_at.min(src_created))
                                .or_insert_with(|| GraphNode {
                                    path: key.clone(),
                                    title: label,
                                    folder: String::new(),
                                    tags: vec![],
                                    status: None,
                                    link_count: 0,
                                    is_focus: false,
                                    kind: "attachment".into(),
                                    created_at: src_created,
                                });
                            all_edges.insert((src_path.clone(), key));
                        }
                    } else if !is_media && link.resolved_path.is_none() && opts.include_unresolved {
                        let key = format!("unresolved:{}", nfc_lower(page_target));
                        if extra_nodes.len() < extra_budget || extra_nodes.contains_key(&key) {
                            extra_nodes
                                .entry(key.clone())
                                .and_modify(|n| n.created_at = n.created_at.min(src_created))
                                .or_insert_with(|| GraphNode {
                                    path: key.clone(),
                                    title: page_target.to_string(),
                                    folder: String::new(),
                                    tags: vec![],
                                    status: None,
                                    link_count: 0,
                                    is_focus: false,
                                    kind: "unresolved".into(),
                                    created_at: src_created,
                                });
                            all_edges.insert((src_path.clone(), key));
                        }
                    }
                }
                if opts.include_attachments {
                    for att in &note.attachments {
                        let key = format!("attachment:{}", nfc_lower(att));
                        if extra_nodes.len() < extra_budget || extra_nodes.contains_key(&key) {
                            let label = att.rsplit('/').next().unwrap_or(att).to_string();
                            extra_nodes
                                .entry(key.clone())
                                .and_modify(|n| n.created_at = n.created_at.min(src_created))
                                .or_insert_with(|| GraphNode {
                                    path: key.clone(),
                                    title: label,
                                    folder: String::new(),
                                    tags: vec![],
                                    status: None,
                                    link_count: 0,
                                    is_focus: false,
                                    kind: "attachment".into(),
                                    created_at: src_created,
                                });
                            all_edges.insert((src_path.clone(), key));
                        }
                    }
                }
            }
        }

        if opts.include_sessions {
            for src_path in &included_notes {
                if let Some(links) = sessions_by_path.get(src_path) {
                    for sl in links {
                        if sl.role == "copilot" {
                            continue;
                        }
                        let key = format!("session:{}:{}", sl.host_id, sl.session_id);
                        if extra_nodes.len() < extra_budget || extra_nodes.contains_key(&key) {
                            let label = if sl.title_snapshot.trim().is_empty() {
                                sl.session_id.chars().take(8).collect()
                            } else {
                                sl.title_snapshot.clone()
                            };
                            extra_nodes
                                .entry(key.clone())
                                .and_modify(|n| n.created_at = n.created_at.min(sl.created_at))
                                .or_insert_with(|| GraphNode {
                                    path: key.clone(),
                                    title: label,
                                    folder: sl.host_id.clone(),
                                    tags: vec![],
                                    status: None,
                                    link_count: 0,
                                    is_focus: false,
                                    kind: "session".into(),
                                    created_at: sl.created_at,
                                });
                            all_edges.insert((src_path.clone(), key));
                        }
                    }
                }
            }
        }

        // Compute in-view degree for every node (including extras)
        let mut deg_in_view: HashMap<&str, usize> = HashMap::new();
        for (s, t) in &all_edges {
            *deg_in_view.entry(s.as_str()).or_default() += 1;
            *deg_in_view.entry(t.as_str()).or_default() += 1;
        }

        let mut nodes: Vec<GraphNode> = included_notes
            .iter()
            .filter_map(|p| {
                let n = self.notes.get(p)?;
                let deg = deg_in_view.get(p.as_str()).copied().unwrap_or(0);
                // If orphans were excluded AFTER extra nodes, still drop 0-degree notes unless focused
                if focus.is_none() && !opts.include_orphans && deg == 0 {
                    return None;
                }
                Some(GraphNode {
                    path: p.clone(),
                    title: n.meta.title.clone(),
                    folder: n.meta.folder.clone(),
                    tags: n.meta.tags.clone(),
                    status: n.meta.status.clone(),
                    link_count: deg,
                    is_focus: focus == Some(p.as_str()),
                    kind: "note".into(),
                    created_at: preferred_note_created_ms(n),
                })
            })
            .collect();

        for mut ex in extra_nodes.into_values() {
            ex.link_count = deg_in_view.get(ex.path.as_str()).copied().unwrap_or(0);
            if ex.link_count > 0 {
                nodes.push(ex);
            }
        }

        nodes.sort_by(|a, b| {
            b.is_focus
                .cmp(&a.is_focus)
                .then(b.link_count.cmp(&a.link_count))
                .then(a.title.cmp(&b.title))
                .then(a.path.cmp(&b.path))
        });

        let idx_by_path: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.path.as_str(), i))
            .collect();

        let mut edges = Vec::new();
        let mut edge_pairs = Vec::new();
        for (s, t) in &all_edges {
            if let (Some(&si), Some(&ti)) =
                (idx_by_path.get(s.as_str()), idx_by_path.get(t.as_str()))
            {
                if si == ti {
                    continue;
                }
                if opts.compact {
                    edge_pairs.push([si, ti]);
                } else {
                    edges.push(GraphEdge {
                        source: s.clone(),
                        target: t.clone(),
                    });
                }
            }
        }

        VaultGraph {
            nodes,
            edges,
            edge_pairs,
            total_notes,
            truncated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphDirection {
    #[default]
    Both,
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone)]
pub struct GraphOptions {
    pub focus_path: Option<String>,
    pub depth: usize,
    pub direction: GraphDirection,
    pub compact: bool,
    pub max_nodes: usize,
    pub include_orphans: bool,
    pub include_unresolved: bool,
    pub include_attachments: bool,
    pub include_sessions: bool,
    pub allowed_paths: Option<HashSet<String>>,
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self {
            focus_path: None,
            depth: 1,
            direction: GraphDirection::Both,
            compact: false,
            max_nodes: 160,
            include_orphans: true,
            include_unresolved: false,
            include_attachments: false,
            include_sessions: false,
            allowed_paths: None,
        }
    }
}

/// Prefer YAML frontmatter `created` / `created_at` / `date` over filesystem `created_at`
/// (which often resets to `mtime` after copying or syncing a vault on Linux/Windows).
fn preferred_note_created_ms(note: &IndexedNote) -> i64 {
    for key in ["created", "created_at", "createdAt", "date"] {
        if let Some(val) = note.properties.get(key) {
            if let Some(ms) = parse_yaml_timestamp_ms(val) {
                return ms;
            }
        }
    }
    if note.meta.created_at > 0 {
        note.meta.created_at
    } else {
        note.meta.updated_at
    }
}

fn parse_yaml_timestamp_ms(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        if n > 1_000_000_000_000 {
            return Some(n);
        }
        if n > 1_000_000_000 {
            return Some(n * 1000);
        }
        return None;
    }
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    let date_prefix = s.get(..10).unwrap_or(s);
    for fmt in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(date_prefix, fmt) {
            if let Some(dt) = d.and_hms_opt(0, 0, 0) {
                return Some(dt.and_utc().timestamp_millis());
            }
        }
    }
    None
}

fn build_line_mask(line: &str) -> Vec<bool> {
    let bytes = line.as_bytes();
    let mut masked = vec![false; bytes.len()];
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' {
                i += 1;
            }
            let end = (i + 1).min(bytes.len());
            for m in &mut masked[start..end] {
                *m = true;
            }
            i = end;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(rel_close) = line[i + 2..].find("]]") {
                let end = i + 2 + rel_close + 2;
                for m in &mut masked[i..end] {
                    *m = true;
                }
                i = end;
                continue;
            }
        }
        if bytes[i] == b'[' || (bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[') {
            let open_br = if bytes[i] == b'!' { i + 1 } else { i };
            if let Some(rel_cb) = line[open_br + 1..].find(']') {
                let cb = open_br + 1 + rel_cb;
                if cb + 1 < bytes.len() && bytes[cb + 1] == b'(' {
                    if let Some(rel_cp) = line[cb + 2..].find(')') {
                        let end = cb + 2 + rel_cp + 1;
                        for m in &mut masked[i..end] {
                            *m = true;
                        }
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    masked
}

/// Find `needle` in `line` outside `[[...]]` links and inline `` `...` `` spans.
fn find_plain_mention(line: &str, needle: &str, ascii_word_boundary: bool) -> Option<usize> {
    let bytes = line.as_bytes();
    let masked = build_line_mask(line);

    let mut search_from = 0;
    while let Some(rel) = line[search_from..].find(needle) {
        let pos = search_from + rel;
        let end = pos + needle.len();
        let inside_masked = masked[pos..end].iter().any(|&b| b);
        if !inside_masked {
            if !ascii_word_boundary {
                return Some(pos);
            }
            let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
            let right_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if left_ok && right_ok {
                return Some(pos);
            }
        }
        search_from = pos + needle.chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn build_folder_children(parent: &str, counts: &BTreeMap<String, usize>) -> Vec<FolderNode> {
    let mut nodes = Vec::new();
    for (path, &count) in counts {
        let is_direct_child = if parent.is_empty() {
            !path.contains('/')
        } else {
            path.strip_prefix(parent)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|rest| !rest.contains('/'))
        };
        if is_direct_child {
            let name = path.rsplit('/').next().unwrap_or(path).to_string();
            let children = build_folder_children(path, counts);
            nodes.push(FolderNode {
                path: path.clone(),
                name,
                note_count: count,
                children,
            });
        }
    }
    nodes
}

fn is_attachment_dir(rel_dir: &str, attachment_folder: &str) -> bool {
    let af = attachment_folder.trim().replace('\\', "/");
    let af = af.trim_matches('/');
    if af.is_empty() {
        return false;
    }
    let rel_low = nfc_lower(rel_dir);
    let af_low = nfc_lower(af);
    rel_low == af_low || rel_low.starts_with(&format!("{af_low}/"))
}

fn walk_vault_dir(
    canon_root: &Path,
    dir: &Path,
    vault_id: &str,
    attachment_folder: &str,
    in_trash: bool,
    prev: Option<&VaultIndex>,
    force_lower: &HashSet<String>,
    idx: &mut VaultIndex,
) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(ft) = entry.file_type() else { continue };
        // Skip symlinks that escape the vault root
        if ft.is_symlink() {
            let Ok(target) = std::fs::canonicalize(&path) else { continue };
            if !target.starts_with(canon_root) {
                continue;
            }
        }
        if ft.is_dir() {
            if !in_trash && (IGNORED_DIRS.contains(&name.as_str()) || name.starts_with('.')) {
                continue;
            }
            if !in_trash {
                if let Ok(rel_os) = path.strip_prefix(canon_root) {
                    let rel_dir = rel_os.to_string_lossy().replace('\\', "/");
                    if !rel_dir.is_empty() && !is_attachment_dir(&rel_dir, attachment_folder) {
                        idx.folders.insert(rel_dir.clone());
                        idx.fingerprint.insert(format!("dir:{rel_dir}"), (0, 0));
                    }
                }
            }
            walk_vault_dir(
                canon_root,
                &path,
                vault_id,
                attachment_folder,
                in_trash,
                prev,
                force_lower,
                idx,
            )?;
        } else if ft.is_file() && is_note_file_name(&name) {
            let max_bytes = max_bytes_for_note_path(&name);
            let Ok(md) = entry.metadata() else { continue };
            if md.len() as usize > max_bytes {
                continue;
            }
            let Ok(rel_os) = path.strip_prefix(canon_root) else { continue };
            let rel = rel_os.to_string_lossy().replace('\\', "/");
            let mtime_ms = meta_mtime_ms(&md);
            let mtime_ns = meta_mtime_ns(&md);
            let fp = (md.len(), mtime_ns);
            idx.fingerprint.insert(rel.clone(), fp);

            let forced = !force_lower.is_empty() && force_lower.contains(&nfc_lower(&rel));
            if !forced {
                let prev_hit = prev.filter(|p| {
                    p.canon_root.as_deref() == Some(canon_root)
                        && p.fingerprint.get(&rel) == Some(&fp)
                });
                if in_trash {
                    if let Some(cached_meta) = prev_hit
                        .and_then(|p| p.trash.get(&rel))
                        .filter(|m| m.vault_id == vault_id)
                    {
                        idx.trash.insert(rel, cached_meta.clone());
                        continue;
                    }
                } else if let Some(cached) = prev_hit
                    .and_then(|p| p.notes.get(&rel))
                    .filter(|n| {
                        n.raw_len == md.len()
                            && n.mtime_ms == mtime_ms
                            && n.meta.vault_id == vault_id
                    })
                {
                    idx.notes.insert(rel, cached.clone());
                    continue;
                }
            }

            let Ok(bytes) = std::fs::read(&path) else { continue };
            let raw = String::from_utf8_lossy(&bytes);
            let indexed = index_note_from_raw(vault_id, &rel, &raw, &md, in_trash);
            if in_trash {
                idx.trash.insert(rel, indexed.meta);
            } else {
                idx.notes.insert(rel, indexed);
            }
        }
    }
    Ok(())
}

fn walk_fingerprint(
    canon_root: &Path,
    dir: &Path,
    attachment_folder: &str,
    in_trash: bool,
    fp: &mut HashMap<String, (u64, i128)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            let Ok(target) = std::fs::canonicalize(&path) else { continue };
            if !target.starts_with(canon_root) {
                continue;
            }
        }
        if ft.is_dir() {
            if !in_trash && (IGNORED_DIRS.contains(&name.as_str()) || name.starts_with('.')) {
                continue;
            }
            if !in_trash {
                if let Ok(rel_os) = path.strip_prefix(canon_root) {
                    let rel_dir = rel_os.to_string_lossy().replace('\\', "/");
                    if !rel_dir.is_empty() && !is_attachment_dir(&rel_dir, attachment_folder) {
                        fp.insert(format!("dir:{rel_dir}"), (0, 0));
                    }
                }
            }
            walk_fingerprint(canon_root, &path, attachment_folder, in_trash, fp);
        } else if ft.is_file() && is_note_file_name(&name) {
            let max_bytes = max_bytes_for_note_path(&name);
            let Ok(md) = entry.metadata() else { continue };
            if md.len() as usize > max_bytes {
                continue;
            }
            if let Ok(rel_os) = path.strip_prefix(canon_root) {
                let rel = rel_os.to_string_lossy().replace('\\', "/");
                fp.insert(rel, (md.len(), meta_mtime_ns(&md)));
            }
        }
    }
}

/// Dispatch indexing for `.md` Markdown notes, `.ipynb` Jupyter notebooks, `.html` artifacts, or `.canvas` boards.
pub fn index_note_from_raw(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    md: &std::fs::Metadata,
    in_trash: bool,
) -> IndexedNote {
    if crate::notebook::is_notebook_path(rel_path) {
        crate::notebook::index_notebook_from_raw(vault_id, rel_path, raw, md, in_trash)
    } else if crate::html::is_html_path(rel_path) {
        crate::html::index_html_from_raw(vault_id, rel_path, raw, md, in_trash)
    } else if crate::canvas::is_canvas_path(rel_path) {
        crate::canvas::index_canvas_from_raw(vault_id, rel_path, raw, md, in_trash)
    } else {
        index_from_raw(vault_id, rel_path, raw, md, in_trash)
    }
}

pub fn index_from_raw(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    md: &std::fs::Metadata,
    in_trash: bool,
) -> IndexedNote {
    let mtime_ms = meta_mtime_ms(md);
    let created_ms = md
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(mtime_ms);
    index_from_raw_with_times(
        vault_id,
        rel_path,
        raw,
        md.len(),
        created_ms,
        mtime_ms,
        in_trash,
    )
}

pub fn index_from_raw_with_times(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    size_bytes: u64,
    created_at: i64,
    updated_at: i64,
    in_trash: bool,
) -> IndexedNote {
    let doc = parse_doc(raw);
    let etag = make_etag(updated_at, raw.as_bytes());

    let display_rel = rel_path.strip_prefix(".trash/").unwrap_or(rel_path);
    let (folder, file_name) = match display_rel.rsplit_once('/') {
        Some((f, n)) => (f.to_string(), n),
        None => (String::new(), display_rel),
    };
    let stem = file_name
        .strip_suffix(".md")
        .or_else(|| file_name.strip_suffix(".MD"))
        .unwrap_or(file_name);
    let title = prop_string(&doc.properties, "title").unwrap_or_else(|| stem.to_string());

    let status = normalize_status(prop_string(&doc.properties, "status"));
    let priority = normalize_priority(prop_string(&doc.properties, "priority"));
    let project = prop_string(&doc.properties, "project");
    let due = prop_string(&doc.properties, "due");
    let pinned = prop_bool(&doc.properties, "pinned");

    let mut tags = prop_tags(&doc.properties);
    for t in parse_inline_tags(&doc.body) {
        if !tags.iter().any(|x| x == &t) {
            tags.push(t);
        }
    }
    let aliases = prop_aliases(&doc.properties);
    let aliases_lower: Vec<String> = aliases.iter().map(|a| nfc_lower(a)).collect();

    let (checks_done, checks_total) = count_checks(&doc.body);
    let outline = parse_outline(&doc.body, doc.frontmatter_lines);
    let blocks = parse_blocks(&doc.body, doc.frontmatter_lines);
    let mut link_pairs = parse_frontmatter_wikilinks(raw, &doc.properties, doc.frontmatter_lines);
    link_pairs.extend(parse_wikilinks_with_contexts(&doc.body, doc.frontmatter_lines));
    let mut outlinks = Vec::with_capacity(link_pairs.len());
    let mut outlink_contexts = Vec::with_capacity(link_pairs.len());
    for (ol, snip, ctx) in link_pairs {
        outlinks.push(ol);
        outlink_contexts.push((snip, ctx));
    }
    let external_links = parse_external_links(raw, &doc.body, &doc.properties, doc.frontmatter_lines);
    let attachments = crate::markdown::parse_attachment_refs(&doc.body);
    let excerpt = make_excerpt(&doc.body, 160);

    let meta = NoteMeta {
        vault_id: vault_id.to_string(),
        path: rel_path.to_string(),
        folder,
        title: title.clone(),
        excerpt,
        status,
        priority,
        project,
        due,
        pinned,
        tags,
        aliases,
        checks_done,
        checks_total,
        created_at,
        updated_at,
        size_bytes,
        etag,
        sessions: vec![],
        in_trash,
        doc_kind: "markdown".into(),
        cell_count: None,
        kernel_lang: None,
        artifact_type: prop_string(&doc.properties, "artifact_type"),
    };

    IndexedNote {
        meta,
        properties: doc.properties,
        outline,
        blocks,
        outlinks,
        outlink_contexts,
        external_links,
        attachments,
        frontmatter_lines: doc.frontmatter_lines,
        body_lower: nfc_lower(&doc.body),
        title_lower: nfc_lower(&title),
        aliases_lower,
        raw_len: size_bytes,
        mtime_ms: updated_at,
    }
}

pub fn meta_mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn meta_mtime_ns(md: &std::fs::Metadata) -> i128 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn fnv1a_64_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Per-directory metadata stamp collected without calling `stat()` on individual note files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirMtimeStamp {
    pub mtime_ns: i128,
    pub entry_count: usize,
    pub entries_hash: u64,
}

/// Snapshot of directory-only metadata across a vault root and its `.trash` subtree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirMtimeFingerprint {
    pub canon_root: Option<PathBuf>,
    pub dirs: BTreeMap<String, DirMtimeStamp>,
}

/// Explicit vault change notification delivered through [`VaultWatchCoordinator::notify_change`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultChangeNotification {
    pub vault_id: String,
    pub rel_path: Option<String>,
    pub at_ms: i64,
}

/// Debounced, deduplicated batch of change notifications for a single vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoalescedVaultChange {
    pub vault_id: String,
    pub rel_paths: BTreeSet<String>,
    pub vault_wide: bool,
    pub coalesced_count: usize,
}

/// Decision computed by [`VaultWatchCoordinator::evaluate_vault`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultWatchDecision {
    /// Directory fingerprint is unchanged, no debounced notification is ready, and the
    /// fallback reconciliation window has not elapsed (0 full scans needed).
    Unchanged,
    /// Explicit `notify_change` events settled past the debounce window.
    DeltaRefresh {
        rel_paths: Vec<String>,
        vault_wide: bool,
        coalesced_count: usize,
    },
    /// Lightweight `probe_dir_mtimes` detected a structural directory change
    /// (file/folder create, delete, or rename).
    DirFingerprintChanged,
    /// Fallback full reconciliation interval elapsed (`now_ms >= last_full_reconcile_ms + fallback_interval_ms`),
    /// catching in-place edits on filesystems that do not bump parent directory mtime.
    FallbackFullReconcile,
}

/// Result of running a coordinated vault poll step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultPollOutcome {
    Unchanged {
        decision: VaultWatchDecision,
        did_full_scan: bool,
    },
    Changed {
        decision: VaultWatchDecision,
        did_full_scan: bool,
    },
}

/// Per-vault watcher telemetry counters for observability and deterministic testing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultWatchStats {
    pub dir_probes: u64,
    pub unchanged_skips: u64,
    pub delta_refreshes: u64,
    pub dir_change_scans: u64,
    pub full_reconciles: u64,
}

/// Probe only directory metadata (`mtime_ns`, tracked entry count, and zero-stat entry-name hash)
/// across a vault and its `.trash` directory. Never calls `metadata()` / `stat()` on individual files.
pub fn probe_dir_mtimes(vault: &VaultConfig) -> DirMtimeFingerprint {
    let root = Path::new(&vault.root_path);
    let Ok(canon_root) = std::fs::canonicalize(root) else {
        return DirMtimeFingerprint::default();
    };
    if !canon_root.is_dir() {
        return DirMtimeFingerprint::default();
    }
    let mut fp = DirMtimeFingerprint {
        canon_root: Some(canon_root.clone()),
        dirs: BTreeMap::new(),
    };
    let mut visited: HashSet<PathBuf> = HashSet::new();
    walk_dir_mtimes(&canon_root, &canon_root, false, &mut visited, &mut fp.dirs);
    let trash_dir = canon_root.join(".trash");
    if std::fs::symlink_metadata(&trash_dir).is_ok_and(|m| m.file_type().is_dir()) {
        walk_dir_mtimes(&canon_root, &trash_dir, true, &mut visited, &mut fp.dirs);
    }
    fp
}

fn walk_dir_mtimes(
    canon_root: &Path,
    dir: &Path,
    in_trash: bool,
    visited: &mut HashSet<PathBuf>,
    out: &mut BTreeMap<String, DirMtimeStamp>,
) {
    let Ok(canon_dir) = std::fs::canonicalize(dir) else {
        return;
    };
    if !canon_dir.starts_with(canon_root) || !visited.insert(canon_dir) {
        return;
    }
    let Ok(dir_md) = std::fs::metadata(dir) else {
        return;
    };
    let mtime_ns = meta_mtime_ns(&dir_md);
    let rel_dir = dir
        .strip_prefix(canon_root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut relevant_names: Vec<(bool, String)> = Vec::new();
    let mut entry_count: usize = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            let Ok(target) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !target.starts_with(canon_root) {
                continue;
            }
            entry_count += 1;
            relevant_names.push((false, name));
            continue;
        }
        if ft.is_dir() {
            if !in_trash && (IGNORED_DIRS.contains(&name.as_str()) || name.starts_with('.')) {
                continue;
            }
            entry_count += 1;
            relevant_names.push((true, name));
            subdirs.push(path);
        } else if ft.is_file() && is_note_file_name(&name) {
            entry_count += 1;
            relevant_names.push((false, name));
        }
    }

    relevant_names.sort();
    let mut entries_hash: u64 = 0xcbf29ce484222325;
    for (is_dir, name) in &relevant_names {
        entries_hash = fnv1a_64_mix(entries_hash, &[if *is_dir { b'D' } else { b'F' }]);
        entries_hash = fnv1a_64_mix(entries_hash, name.as_bytes());
        entries_hash = fnv1a_64_mix(entries_hash, &[0]);
    }

    out.insert(
        rel_dir,
        DirMtimeStamp {
            mtime_ns,
            entry_count,
            entries_hash,
        },
    );

    for sub in subdirs {
        walk_dir_mtimes(canon_root, &sub, in_trash, visited, out);
    }
}

#[derive(Debug, Default)]
struct PendingVaultEvents {
    rel_paths: BTreeSet<String>,
    vault_wide: bool,
    first_event_ms: i64,
    last_event_ms: i64,
    count: usize,
}

impl PendingVaultEvents {
    fn is_ready(&self, now_ms: i64, debounce_ms: i64) -> bool {
        if now_ms < self.first_event_ms || now_ms < self.last_event_ms {
            return true;
        }
        let max_wait_ms = debounce_ms.saturating_mul(4).max(debounce_ms);
        now_ms.saturating_sub(self.last_event_ms) >= debounce_ms
            || now_ms.saturating_sub(self.first_event_ms) >= max_wait_ms
    }

    fn into_coalesced(self, vault_id: String) -> CoalescedVaultChange {
        CoalescedVaultChange {
            vault_id,
            rel_paths: self.rel_paths,
            vault_wide: self.vault_wide,
            coalesced_count: self.count,
        }
    }
}

#[derive(Debug, Default)]
struct VaultWatchState {
    dir_fp: Option<DirMtimeFingerprint>,
    last_full_reconcile_ms: Option<i64>,
    stats: VaultWatchStats,
}

#[derive(Debug, Default)]
struct WatchCoordinatorInner {
    vaults: HashMap<String, VaultWatchState>,
    pending: HashMap<String, PendingVaultEvents>,
}

/// Hybrid zero-extra-dependency vault watcher combining:
/// 1. An explicit async notification channel (`notify_change`) with 200ms debounced delta refresh,
/// 2. A lightweight directory-only metadata fingerprint (`probe_dir_mtimes`) that skips full
///    file stat/hashing whenever directory mtimes and entry counts/names are unchanged, and
/// 3. A deterministic 30s full fallback reconciliation interval catching in-place edits on
///    filesystems that do not bump parent directory mtime.
pub struct VaultWatchCoordinator {
    debounce_ms: i64,
    fallback_interval_ms: i64,
    inner: Mutex<WatchCoordinatorInner>,
    event_tx: tokio::sync::mpsc::UnboundedSender<VaultChangeNotification>,
    event_rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<VaultChangeNotification>>,
}

impl Default for VaultWatchCoordinator {
    fn default() -> Self {
        Self::new(DEFAULT_WATCH_DEBOUNCE_MS, DEFAULT_WATCH_FALLBACK_INTERVAL_MS)
    }
}

impl VaultWatchCoordinator {
    pub fn new(debounce_ms: i64, fallback_interval_ms: i64) -> Self {
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            debounce_ms: debounce_ms.max(0),
            fallback_interval_ms: fallback_interval_ms.max(1),
            inner: Mutex::new(WatchCoordinatorInner::default()),
            event_tx,
            event_rx: tokio::sync::Mutex::new(event_rx),
        }
    }

    pub fn debounce_ms(&self) -> i64 {
        self.debounce_ms
    }

    pub fn fallback_interval_ms(&self) -> i64 {
        self.fallback_interval_ms
    }

    /// Seed initial directory fingerprint and reconciliation timestamp after an initial vault scan.
    pub fn seed_vault(&self, vault: &VaultConfig, now_ms: i64) {
        let fp = probe_dir_mtimes(vault);
        self.record_vault_synced_with_fp(&vault.id, fp, now_ms);
    }

    /// Record that a vault was just refreshed internally so the watcher does not trigger a redundant scan.
    pub fn record_vault_synced(&self, vault: &VaultConfig, now_ms: i64) {
        self.seed_vault(vault, now_ms);
    }

    /// Commit a pre-scan directory fingerprint and reconciliation timestamp after a scan succeeds.
    pub fn record_vault_synced_with_fp(
        &self,
        vault_id: &str,
        fp: DirMtimeFingerprint,
        now_ms: i64,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let st = inner.vaults.entry(vault_id.to_string()).or_default();
        st.dir_fp = Some(fp);
        st.last_full_reconcile_ms = Some(now_ms);
    }

    /// Re-buffer a coalesced change batch after a transient scan failure without re-signaling the
    /// async event channel (preventing hot retry spin-loops; the next periodic tick will retry).
    pub fn requeue_coalesced_change(&self, batch: CoalescedVaultChange, now_ms: i64) {
        let mut inner = self.inner.lock().unwrap();
        let entry = inner
            .pending
            .entry(batch.vault_id)
            .or_insert_with(|| PendingVaultEvents {
                rel_paths: BTreeSet::new(),
                vault_wide: false,
                first_event_ms: now_ms,
                last_event_ms: now_ms,
                count: 0,
            });
        entry.first_event_ms = entry.first_event_ms.min(now_ms);
        entry.last_event_ms = entry.last_event_ms.max(now_ms);
        entry.count = entry.count.saturating_add(batch.coalesced_count);
        entry.vault_wide |= batch.vault_wide;
        entry.rel_paths.extend(batch.rel_paths);
    }

    /// Drop tracking and buffered notifications for a removed vault.
    pub fn remove_vault(&self, vault_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.vaults.remove(vault_id);
        inner.pending.remove(vault_id);
    }

    /// Return the last full reconciliation timestamp recorded for `vault_id`, if any.
    pub fn last_full_reconcile_ms(&self, vault_id: &str) -> Option<i64> {
        self.inner
            .lock()
            .unwrap()
            .vaults
            .get(vault_id)
            .and_then(|s| s.last_full_reconcile_ms)
    }

    /// Return a snapshot of watch telemetry counters for `vault_id`.
    pub fn stats(&self, vault_id: &str) -> VaultWatchStats {
        self.inner
            .lock()
            .unwrap()
            .vaults
            .get(vault_id)
            .map(|s| s.stats.clone())
            .unwrap_or_default()
    }

    /// Signal a known or hook-detected change in `vault_id` (optionally scoped to `rel_path`),
    /// waking the async watcher immediately for a coalesced debounced delta refresh.
    pub fn notify_change(&self, vault_id: impl Into<String>, rel_path: Option<String>) {
        self.notify_change_at(vault_id, rel_path, current_epoch_ms());
    }

    /// Deterministic timestamped variant of [`Self::notify_change`] for controlled scheduling and tests.
    pub fn notify_change_at(
        &self,
        vault_id: impl Into<String>,
        rel_path: Option<String>,
        now_ms: i64,
    ) {
        let vault_id = vault_id.into();
        let normalized_path = rel_path.and_then(|p| {
            let clean = p.trim().replace('\\', "/");
            let clean = clean.trim_matches('/').to_string();
            if clean.is_empty() {
                None
            } else {
                Some(clean)
            }
        });
        {
            let mut inner = self.inner.lock().unwrap();
            let entry = inner
                .pending
                .entry(vault_id.clone())
                .or_insert_with(|| PendingVaultEvents {
                    rel_paths: BTreeSet::new(),
                    vault_wide: false,
                    first_event_ms: now_ms,
                    last_event_ms: now_ms,
                    count: 0,
                });
            entry.last_event_ms = entry.last_event_ms.max(now_ms);
            entry.count += 1;
            match &normalized_path {
                Some(p) => {
                    entry.rel_paths.insert(p.clone());
                }
                None => {
                    entry.vault_wide = true;
                }
            }
        }
        let _ = self.event_tx.send(VaultChangeNotification {
            vault_id,
            rel_path: normalized_path,
            at_ms: now_ms,
        });
    }

    /// Drain all buffered notifications whose debounce window has settled by `now_ms`.
    pub fn take_ready_changes(&self, now_ms: i64) -> Vec<CoalescedVaultChange> {
        let mut inner = self.inner.lock().unwrap();
        let ready_ids: Vec<String> = inner
            .pending
            .iter()
            .filter(|(_, p)| p.is_ready(now_ms, self.debounce_ms))
            .map(|(vid, _)| vid.clone())
            .collect();
        let mut out = Vec::with_capacity(ready_ids.len());
        for vid in ready_ids {
            if let Some(p) = inner.pending.remove(&vid) {
                out.push(p.into_coalesced(vid));
            }
        }
        out.sort_by(|a, b| a.vault_id.cmp(&b.vault_id));
        out
    }

    /// Drain all currently buffered notifications regardless of timestamp (used after `coalesce_burst`).
    pub fn take_all_pending_changes(&self) -> Vec<CoalescedVaultChange> {
        let mut inner = self.inner.lock().unwrap();
        let drained: Vec<(String, PendingVaultEvents)> = inner.pending.drain().collect();
        let mut out: Vec<CoalescedVaultChange> = drained
            .into_iter()
            .map(|(vid, p)| p.into_coalesced(vid))
            .collect();
        out.sort_by(|a, b| a.vault_id.cmp(&b.vault_id));
        out
    }

    /// Cancel-safe async wait for the next explicit change notification.
    pub async fn recv_notification(&self) -> Option<VaultChangeNotification> {
        let mut rx = self.event_rx.lock().await;
        rx.recv().await
    }

    /// Coalesce a burst of arriving notifications on the async channel until `debounce_ms`
    /// of quiet elapses (bounded by `4 * debounce_ms` max wait so continuous bursts still flush).
    pub async fn coalesce_burst(&self) {
        let debounce = Duration::from_millis(self.debounce_ms.max(0) as u64);
        if debounce.is_zero() {
            let mut rx = self.event_rx.lock().await;
            while rx.try_recv().is_ok() {}
            return;
        }
        let max_deadline = tokio::time::Instant::now() + debounce.saturating_mul(4);
        let mut quiet_deadline = (tokio::time::Instant::now() + debounce).min(max_deadline);
        let mut rx = self.event_rx.lock().await;
        loop {
            tokio::select! {
                biased;
                msg = rx.recv() => {
                    match msg {
                        Some(_) => {
                            let now = tokio::time::Instant::now();
                            if now >= max_deadline {
                                while rx.try_recv().is_ok() {}
                                break;
                            }
                            quiet_deadline = (now + debounce).min(max_deadline);
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep_until(quiet_deadline) => {
                    while rx.try_recv().is_ok() {}
                    break;
                }
            }
        }
    }

    /// Decide whether `vault` can be skipped (`Unchanged`), requires a debounced `DeltaRefresh`,
    /// had a `DirFingerprintChanged`, or reached `FallbackFullReconcile` at `now_ms`.
    pub fn evaluate_vault(&self, vault: &VaultConfig, now_ms: i64) -> VaultWatchDecision {
        enum Phase {
            ReadyDelta(PendingVaultEvents),
            DeferDebouncing,
            Fallback,
            ProbeDir,
        }

        let phase = {
            let mut inner = self.inner.lock().unwrap();
            let fallback_due = inner
                .vaults
                .get(&vault.id)
                .and_then(|s| s.last_full_reconcile_ms)
                .map_or(true, |last| {
                    now_ms < last || now_ms >= last.saturating_add(self.fallback_interval_ms)
                });
            if let Some(p) = inner.pending.get(&vault.id) {
                if p.is_ready(now_ms, self.debounce_ms) {
                    let taken = inner.pending.remove(&vault.id).unwrap();
                    Phase::ReadyDelta(taken)
                } else if fallback_due {
                    Phase::Fallback
                } else {
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.stats.unchanged_skips += 1;
                    Phase::DeferDebouncing
                }
            } else if fallback_due {
                Phase::Fallback
            } else {
                Phase::ProbeDir
            }
        };

        match phase {
            Phase::DeferDebouncing => VaultWatchDecision::Unchanged,
            Phase::ReadyDelta(p) => {
                let probed = probe_dir_mtimes(vault);
                let mut inner = self.inner.lock().unwrap();
                let st = inner.vaults.entry(vault.id.clone()).or_default();
                st.dir_fp = Some(probed);
                if p.vault_wide || st.last_full_reconcile_ms.is_none() {
                    st.last_full_reconcile_ms = Some(now_ms);
                }
                st.stats.delta_refreshes += 1;
                VaultWatchDecision::DeltaRefresh {
                    rel_paths: p.rel_paths.into_iter().collect(),
                    vault_wide: p.vault_wide,
                    coalesced_count: p.count,
                }
            }
            Phase::Fallback => {
                let probed = probe_dir_mtimes(vault);
                let mut inner = self.inner.lock().unwrap();
                let st = inner.vaults.entry(vault.id.clone()).or_default();
                st.dir_fp = Some(probed);
                st.last_full_reconcile_ms = Some(now_ms);
                st.stats.full_reconciles += 1;
                VaultWatchDecision::FallbackFullReconcile
            }
            Phase::ProbeDir => {
                let probed = probe_dir_mtimes(vault);
                let mut inner = self.inner.lock().unwrap();
                let st = inner.vaults.entry(vault.id.clone()).or_default();
                st.stats.dir_probes += 1;
                if st.dir_fp.as_ref() == Some(&probed) {
                    st.stats.unchanged_skips += 1;
                    VaultWatchDecision::Unchanged
                } else {
                    st.dir_fp = Some(probed);
                    st.stats.dir_change_scans += 1;
                    VaultWatchDecision::DirFingerprintChanged
                }
            }
        }
    }

    fn execute_delta_refresh(
        vault: &VaultConfig,
        prev: Option<&VaultIndex>,
        rel_paths: &[String],
        vault_wide: bool,
        coalesced_count: usize,
    ) -> Result<(VaultPollOutcome, Option<VaultIndex>)> {
        // Always force-reparse explicitly notified paths, even when combined with a vault-wide notice.
        let force_refs: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
        let fresh = VaultIndex::scan_incremental(vault, prev, &force_refs)?;
        fn note_etag<'a>(idx: &'a VaultIndex, rp: &str) -> Option<&'a str> {
            let key = idx.canonical_note_key(rp).unwrap_or(rp);
            idx.notes.get(key).map(|n| n.meta.etag.as_str())
        }
        let changed = match prev {
            None => true,
            Some(p) => {
                p.canon_root != fresh.canon_root
                    || p.fingerprint != fresh.fingerprint
                    || rel_paths
                        .iter()
                        .any(|rp| note_etag(p, rp) != note_etag(&fresh, rp))
            }
        };
        let decision = VaultWatchDecision::DeltaRefresh {
            rel_paths: rel_paths.to_vec(),
            vault_wide,
            coalesced_count,
        };
        if changed {
            Ok((
                VaultPollOutcome::Changed {
                    decision,
                    did_full_scan: true,
                },
                Some(fresh),
            ))
        } else {
            Ok((
                VaultPollOutcome::Unchanged {
                    decision,
                    did_full_scan: true,
                },
                None,
            ))
        }
    }

    /// Execute a coalesced change batch (typically drained after [`Self::coalesce_burst`])
    /// and commit the pre-scan directory fingerprint & telemetry counters only after scan succeeds.
    pub fn apply_coalesced_change(
        &self,
        vault: &VaultConfig,
        prev: Option<&VaultIndex>,
        batch: &CoalescedVaultChange,
        now_ms: i64,
    ) -> Result<(VaultPollOutcome, Option<VaultIndex>)> {
        let pre_fp = probe_dir_mtimes(vault);
        let rel_paths: Vec<String> = batch.rel_paths.iter().cloned().collect();
        let res = Self::execute_delta_refresh(
            vault,
            prev,
            &rel_paths,
            batch.vault_wide,
            batch.coalesced_count,
        )?;
        let mut inner = self.inner.lock().unwrap();
        let st = inner.vaults.entry(vault.id.clone()).or_default();
        st.dir_fp = Some(pre_fp);
        if batch.vault_wide || st.last_full_reconcile_ms.is_none() {
            st.last_full_reconcile_ms = Some(now_ms);
        }
        st.stats.delta_refreshes += 1;
        Ok(res)
    }

    /// Run one coordinated poll cycle for `vault` at `now_ms`.
    ///
    /// - Captures `pre_fp = probe_dir_mtimes(vault)` before scanning and commits `dir_fp`,
    ///   `last_full_reconcile_ms`, and popped pending notifications only after scan returns `Ok`.
    /// - Returns `(VaultPollOutcome::Unchanged { did_full_scan: false, .. }, None)` without
    ///   stat'ing any individual file when directory fingerprints are unchanged and fallback
    ///   reconciliation is not due.
    /// - Performs a delta/incremental scan when a debounced notification, directory fingerprint
    ///   change, or fallback reconciliation interval triggers.
    pub fn poll_vault(
        &self,
        vault: &VaultConfig,
        prev: Option<&VaultIndex>,
        now_ms: i64,
    ) -> Result<(VaultPollOutcome, Option<VaultIndex>)> {
        enum PollPlan {
            DeferDebouncing,
            ReadyDelta {
                rel_paths: Vec<String>,
                vault_wide: bool,
                coalesced_count: usize,
            },
            Fallback,
            ProbeDir,
        }

        let plan = {
            let mut inner = self.inner.lock().unwrap();
            let fallback_due = inner
                .vaults
                .get(&vault.id)
                .and_then(|s| s.last_full_reconcile_ms)
                .map_or(true, |last| {
                    now_ms < last || now_ms >= last.saturating_add(self.fallback_interval_ms)
                });
            if let Some(p) = inner.pending.get(&vault.id) {
                if p.is_ready(now_ms, self.debounce_ms) {
                    PollPlan::ReadyDelta {
                        rel_paths: p.rel_paths.iter().cloned().collect(),
                        vault_wide: p.vault_wide,
                        coalesced_count: p.count,
                    }
                } else if fallback_due {
                    PollPlan::Fallback
                } else {
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.stats.unchanged_skips += 1;
                    PollPlan::DeferDebouncing
                }
            } else if fallback_due {
                PollPlan::Fallback
            } else {
                PollPlan::ProbeDir
            }
        };

        match plan {
            PollPlan::DeferDebouncing => Ok((
                VaultPollOutcome::Unchanged {
                    decision: VaultWatchDecision::Unchanged,
                    did_full_scan: false,
                },
                None,
            )),
            PollPlan::ReadyDelta {
                rel_paths,
                vault_wide,
                coalesced_count,
            } => {
                let pre_fp = probe_dir_mtimes(vault);
                let res = Self::execute_delta_refresh(
                    vault,
                    prev,
                    &rel_paths,
                    vault_wide,
                    coalesced_count,
                )?;
                let mut inner = self.inner.lock().unwrap();
                if inner
                    .pending
                    .get(&vault.id)
                    .is_some_and(|p| p.count == coalesced_count)
                {
                    inner.pending.remove(&vault.id);
                }
                let st = inner.vaults.entry(vault.id.clone()).or_default();
                st.dir_fp = Some(pre_fp);
                if vault_wide || st.last_full_reconcile_ms.is_none() {
                    st.last_full_reconcile_ms = Some(now_ms);
                }
                st.stats.delta_refreshes += 1;
                Ok(res)
            }
            PollPlan::ProbeDir => {
                let pre_fp = probe_dir_mtimes(vault);
                let dir_unchanged = {
                    let mut inner = self.inner.lock().unwrap();
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.stats.dir_probes += 1;
                    if st.dir_fp.as_ref() == Some(&pre_fp) {
                        st.stats.unchanged_skips += 1;
                        true
                    } else {
                        false
                    }
                };
                if dir_unchanged {
                    return Ok((
                        VaultPollOutcome::Unchanged {
                            decision: VaultWatchDecision::Unchanged,
                            did_full_scan: false,
                        },
                        None,
                    ));
                }
                let disk_fp = VaultIndex::disk_fingerprint(vault);
                let canon_root = std::fs::canonicalize(Path::new(&vault.root_path)).ok();
                let same = prev.is_some_and(|idx| {
                    idx.canon_root.as_deref() == canon_root.as_deref() && idx.fingerprint == disk_fp
                });
                if same {
                    let mut inner = self.inner.lock().unwrap();
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.dir_fp = Some(pre_fp);
                    st.stats.dir_change_scans += 1;
                    Ok((
                        VaultPollOutcome::Unchanged {
                            decision: VaultWatchDecision::DirFingerprintChanged,
                            did_full_scan: false,
                        },
                        None,
                    ))
                } else {
                    let fresh = VaultIndex::scan_incremental(vault, prev, &[])?;
                    let mut inner = self.inner.lock().unwrap();
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.dir_fp = Some(pre_fp);
                    st.stats.dir_change_scans += 1;
                    Ok((
                        VaultPollOutcome::Changed {
                            decision: VaultWatchDecision::DirFingerprintChanged,
                            did_full_scan: true,
                        },
                        Some(fresh),
                    ))
                }
            }
            PollPlan::Fallback => {
                let pre_fp = probe_dir_mtimes(vault);
                let disk_fp = VaultIndex::disk_fingerprint(vault);
                let canon_root = std::fs::canonicalize(Path::new(&vault.root_path)).ok();
                let same = prev.is_some_and(|idx| {
                    idx.canon_root.as_deref() == canon_root.as_deref() && idx.fingerprint == disk_fp
                });
                if same {
                    let mut inner = self.inner.lock().unwrap();
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.dir_fp = Some(pre_fp);
                    st.last_full_reconcile_ms = Some(now_ms);
                    st.stats.full_reconciles += 1;
                    Ok((
                        VaultPollOutcome::Unchanged {
                            decision: VaultWatchDecision::FallbackFullReconcile,
                            did_full_scan: true,
                        },
                        None,
                    ))
                } else {
                    let fresh = VaultIndex::scan_incremental(vault, prev, &[])?;
                    let mut inner = self.inner.lock().unwrap();
                    let st = inner.vaults.entry(vault.id.clone()).or_default();
                    st.dir_fp = Some(pre_fp);
                    st.last_full_reconcile_ms = Some(now_ms);
                    st.stats.full_reconciles += 1;
                    Ok((
                        VaultPollOutcome::Changed {
                            decision: VaultWatchDecision::FallbackFullReconcile,
                            did_full_scan: true,
                        },
                        Some(fresh),
                    ))
                }
            }
        }
    }
}

/// Detect image MIME type from magic header bytes (strict header validation).
pub fn detect_image_mime(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(("image/png", "png"));
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", "jpg"));
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some(("image/gif", "gif"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", "webp"));
    }
    None
}

/// Save a pasted/uploaded image inside the vault's attachment folder and return the vault-relative path.
/// Preserves compound `.excalidraw.png` suffix for re-editable Excalidraw whiteboards.
pub fn save_image_asset(vault: &VaultConfig, filename: &str, bytes: &[u8]) -> Result<(String, String)> {
    if bytes.is_empty() || bytes.len() > MAX_ASSET_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.assetTooLarge",
            "Image size must be between 1 byte and 15 MiB",
        ));
    }
    let Some((mime, ext)) = detect_image_mime(bytes) else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.unsupportedImage",
            "Only PNG, JPEG, GIF, and WebP images are supported",
        ));
    };
    let folder = normalize_folder(&vault.attachment_folder).unwrap_or_else(|_| "attachments".into());
    let is_excalidraw = ext == "png" && filename.to_ascii_lowercase().ends_with(".excalidraw.png");
    let stem = if is_excalidraw {
        &filename[..filename.len() - ".excalidraw.png".len()]
    } else {
        filename.rsplit_once('.').map(|(s, _)| s).unwrap_or(filename)
    };
    let safe_stem = sanitize_filename(stem);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let short = &uuid::Uuid::new_v4().to_string()[..6];
    let full_ext = if is_excalidraw { "excalidraw.png" } else { ext };
    let fname = format!("{safe_stem}-{stamp}-{short}.{full_ext}");
    let rel = if folder.is_empty() {
        fname
    } else {
        format!("{folder}/{fname}")
    };
    let full = resolve_in_vault(Path::new(&vault.root_path), &rel, false)?;
    atomic_write(&full, bytes)?;
    Ok((rel, mime.to_string()))
}

fn asset_candidates(vault: &VaultConfig, note_path: Option<&str>, asset_ref: &str) -> Vec<String> {
    let raw_clean = asset_ref.trim().replace('\\', "/");
    let decoded = raw_clean.replace("%20", " ");
    let mut refs: Vec<&str> = vec![raw_clean.as_str()];
    if decoded != raw_clean {
        refs.push(decoded.as_str());
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut push_unique = |cand: String| {
        if !candidates.contains(&cand) {
            candidates.push(cand);
        }
    };
    for clean_ref in refs {
        if let Ok(norm) = normalize_rel_path(clean_ref) {
            push_unique(norm);
        }
        if let Some(np) = note_path {
            if let Some(resolved) = resolve_relative_asset_path(np, clean_ref) {
                push_unique(resolved);
            }
        }
        if !clean_ref.contains('/') && !vault.attachment_folder.is_empty() {
            let joined = format!("{}/{}", vault.attachment_folder.trim_matches('/'), clean_ref);
            if let Ok(norm) = normalize_rel_path(&joined) {
                push_unique(norm);
            }
        }
    }
    candidates
}

/// Overwrite an existing image asset inside the vault in place (used when re-editing an `.excalidraw.png` whiteboard).
pub fn overwrite_image_asset(
    vault: &VaultConfig,
    note_path: Option<&str>,
    asset_ref: &str,
    bytes: &[u8],
) -> Result<(String, String)> {
    if bytes.is_empty() || bytes.len() > MAX_ASSET_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.assetTooLarge",
            "Image size must be between 1 byte and 15 MiB",
        ));
    }
    let Some((mime, _)) = detect_image_mime(bytes) else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.unsupportedImage",
            "Only PNG, JPEG, GIF, and WebP images are supported",
        ));
    };
    let root = Path::new(&vault.root_path);
    let candidates = asset_candidates(vault, note_path, asset_ref);
    if candidates.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            format!("Invalid image asset path: {asset_ref}"),
        ));
    }
    for cand in &candidates {
        if !is_supported_image_ext(cand) {
            continue;
        }
        if let Ok(full) = resolve_in_vault(root, cand, false) {
            if full.is_file() {
                atomic_write(&full, bytes)?;
                return Ok((cand.clone(), mime.to_string()));
            }
        }
    }
    // If target did not exist yet, only allow creating an image path strictly inside the attachment folder
    let folder = normalize_folder(&vault.attachment_folder).unwrap_or_else(|_| "attachments".into());
    for cand in &candidates {
        if !is_supported_image_ext(cand) {
            continue;
        }
        let in_attachment_dir = if folder.is_empty() {
            !cand.contains('/')
        } else {
            cand.starts_with(&format!("{folder}/"))
        };
        if in_attachment_dir {
            let full = resolve_in_vault(root, cand, false)?;
            atomic_write(&full, bytes)?;
            return Ok((cand.clone(), mime.to_string()));
        }
    }
    bail!(AppError::coded(
        error_codes::INVALID_PARAMS,
        "notes.unsupportedImage",
        format!("Refused to overwrite non-image or out-of-folder asset path: {asset_ref}"),
    ));
}

/// Allocate a unique vault-relative `.excalidraw.png` path inside the vault's attachment folder without writing yet.
pub fn allocate_board_rel_path(vault: &VaultConfig, filename_hint: Option<&str>) -> String {
    let folder = normalize_folder(&vault.attachment_folder).unwrap_or_else(|_| "attachments".into());
    let raw = filename_hint.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("whiteboard");
    let stem = raw
        .strip_suffix(".excalidraw.png")
        .or_else(|| raw.strip_suffix(".png"))
        .unwrap_or(raw);
    let safe_stem = sanitize_filename(stem);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let short = &uuid::Uuid::new_v4().to_string()[..6];
    let fname = format!("{safe_stem}-{stamp}-{short}.excalidraw.png");
    if folder.is_empty() {
        fname
    } else {
        format!("{folder}/{fname}")
    }
}

/// Resolve an existing image asset inside the vault, returning `(canonical_rel_path, full_path, bytes, mime)`.
pub fn resolve_existing_image_asset(
    vault: &VaultConfig,
    note_path: Option<&str>,
    asset_ref: &str,
) -> Result<(String, PathBuf, Vec<u8>, String)> {
    let root = Path::new(&vault.root_path);
    let candidates = asset_candidates(vault, note_path, asset_ref);

    for cand in candidates {
        if !is_supported_image_ext(&cand) {
            continue;
        }
        if let Ok(full) = resolve_in_vault(root, &cand, false) {
            if full.is_file() {
                let md = std::fs::metadata(&full)?;
                if md.len() as usize > MAX_ASSET_BYTES {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.assetTooLarge",
                        "Asset exceeds 15 MiB limit",
                    ));
                }
                let bytes = std::fs::read(&full)?;
                let Some((mime, _)) = detect_image_mime(&bytes) else {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.unsupportedImage",
                        "File is not a supported image",
                    ));
                };
                return Ok((cand, full, bytes, mime.to_string()));
            }
        }
    }
    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "notes.assetNotFound",
        format!("Image asset not found: {asset_ref}"),
    ));
}

/// True when `path` ends with a supported media extension (raster image, SVG, PDF, audio, or video).
pub fn is_supported_media_ext(path: &str) -> bool {
    let low = path.trim().to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".pdf", ".mp3", ".wav", ".m4a", ".ogg",
        ".flac", ".mp4", ".webm", ".mov",
    ]
    .iter()
    .any(|ext| low.ends_with(ext))
}

fn classify_media_ext(path: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let low = path.trim().to_ascii_lowercase();
    let ext = low.rsplit_once('.')?.1;
    match ext {
        "png" => Some(("image/png", "png", "image")),
        "jpg" | "jpeg" => Some(("image/jpeg", "jpg", "image")),
        "gif" => Some(("image/gif", "gif", "image")),
        "webp" => Some(("image/webp", "webp", "image")),
        "svg" => Some(("image/svg+xml", "svg", "image")),
        "pdf" => Some(("application/pdf", "pdf", "pdf")),
        "mp3" => Some(("audio/mpeg", "mp3", "audio")),
        "wav" => Some(("audio/wav", "wav", "audio")),
        "m4a" => Some(("audio/mp4", "m4a", "audio")),
        "ogg" => Some(("audio/ogg", "ogg", "audio")),
        "flac" => Some(("audio/flac", "flac", "audio")),
        "mp4" => Some(("video/mp4", "mp4", "video")),
        "webm" => Some(("video/webm", "webm", "video")),
        "mov" => Some(("video/quicktime", "mov", "video")),
        _ => None,
    }
}

/// Validate magic bytes / SVG header for vault media assets (images, safe SVG, PDF, audio, video).
pub fn detect_media_mime(
    filename_hint: &str,
    head: &[u8],
) -> Option<(&'static str, &'static str, &'static str)> {
    if let Some((mime, ext)) = detect_image_mime(head) {
        return Some((mime, ext, "image"));
    }
    if head.len() >= 5 && head.starts_with(b"%PDF-") {
        return Some(("application/pdf", "pdf", "pdf"));
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        return Some(("audio/wav", "wav", "audio"));
    }
    if head.len() >= 4 && head.starts_with(b"OggS") {
        return Some(("audio/ogg", "ogg", "audio"));
    }
    if head.len() >= 4 && head.starts_with(b"fLaC") {
        return Some(("audio/flac", "flac", "audio"));
    }
    if head.len() >= 4 && head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(("video/webm", "webm", "video"));
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        let low = filename_hint.trim().to_ascii_lowercase();
        if low.ends_with(".m4a") || &head[8..12] == b"M4A " {
            return Some(("audio/mp4", "m4a", "audio"));
        }
        if low.ends_with(".mov") || &head[8..12] == b"qt  " {
            return Some(("video/quicktime", "mov", "video"));
        }
        return Some(("video/mp4", "mp4", "video"));
    }
    if head.len() >= 3
        && (head.starts_with(b"ID3") || (head[0] == 0xFF && (head[1] & 0xE0) == 0xE0))
        && filename_hint.trim().to_ascii_lowercase().ends_with(".mp3")
    {
        return Some(("audio/mpeg", "mp3", "audio"));
    }
    if filename_hint.trim().to_ascii_lowercase().ends_with(".svg") && !head.contains(&0) {
        let valid_text = match std::str::from_utf8(head) {
            Ok(s) => Some(s),
            Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => {
                std::str::from_utf8(&head[..e.valid_up_to()]).ok()
            }
            Err(_) => None,
        };
        if let Some(text) = valid_text {
            let trimmed = text.trim_start_matches('\u{feff}').trim_start();
            let low = trimmed.to_ascii_lowercase();
            if low.starts_with("<svg")
                || ((low.starts_with("<?xml")
                    || low.starts_with("<!--")
                    || low.starts_with("<!doctype svg"))
                    && low.contains("<svg"))
            {
                return Some(("image/svg+xml", "svg", "image"));
            }
        }
    }
    None
}

/// Resolve an existing vault media asset (image / SVG / PDF / audio / video) without loading the
/// entire file into RAM. Returns `(canonical_rel, full_path, size_bytes, mime_type, preview_kind, etag)`.
pub fn resolve_existing_media_asset(
    vault: &VaultConfig,
    note_path: Option<&str>,
    asset_ref: &str,
) -> Result<(String, PathBuf, u64, String, &'static str, String)> {
    use std::io::Read as _;
    let root = Path::new(&vault.root_path);
    let candidates = asset_candidates(vault, note_path, asset_ref);

    for cand in candidates {
        let Some((_, _, ext_kind)) = classify_media_ext(&cand) else {
            continue;
        };
        if let Ok(full) = resolve_in_vault(root, &cand, false) {
            if full.is_file() {
                let md = std::fs::metadata(&full)?;
                let size_bytes = md.len();
                let is_svg = cand.to_ascii_lowercase().ends_with(".svg");
                let max_bytes = if is_svg {
                    MAX_SVG_ASSET_BYTES
                } else if ext_kind == "image" {
                    MAX_ASSET_BYTES as u64
                } else {
                    MAX_MEDIA_ASSET_BYTES
                };
                if size_bytes == 0 || size_bytes > max_bytes {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.assetTooLarge",
                        format!("Asset size exceeds limit ({} MiB)", max_bytes / (1024 * 1024)),
                    ));
                }
                let mut f = std::fs::File::open(&full)?;
                let mut head = Vec::with_capacity(4096.min(size_bytes as usize));
                (&mut f).take(4096).read_to_end(&mut head)?;
                let Some((mime, _, kind)) = detect_media_mime(&cand, &head) else {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.unsupportedMedia",
                        format!("Unsupported or corrupted media file: {cand}"),
                    ));
                };
                if kind != ext_kind {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.unsupportedMedia",
                        format!("File content does not match extension: {cand}"),
                    ));
                }
                let mtime_ns = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let etag = format!("{size_bytes:x}-{mtime_ns:x}");
                return Ok((cand, full, size_bytes, mime.to_string(), kind, etag));
            }
        }
    }
    bail!(AppError::coded(
        error_codes::NOT_FOUND,
        "notes.assetNotFound",
        format!("Media asset not found: {asset_ref}"),
    ));
}

/// Read a bounded byte slice (`<= MAX_ASSET_CHUNK_BYTES`) from a validated vault media file.
pub fn read_asset_chunk(full_path: &Path, offset: u64, length: usize) -> Result<(Vec<u8>, u64, bool)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = std::fs::File::open(full_path)?;
    let total = f.metadata()?.len();
    if offset >= total {
        return Ok((Vec::new(), total, true));
    }
    let want = length.clamp(1, MAX_ASSET_CHUNK_BYTES) as u64;
    let remaining = total.saturating_sub(offset);
    let to_read = want.min(remaining) as usize;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; to_read];
    let mut read_total = 0usize;
    while read_total < to_read {
        let n = f.read(&mut buf[read_total..])?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    buf.truncate(read_total);
    let eof = offset + read_total as u64 >= total;
    Ok((buf, total, eof))
}

/// Save a pasted/dropped media attachment (image, SVG, PDF, audio, or video) inside the vault's attachment folder.
pub fn save_media_asset(
    vault: &VaultConfig,
    filename: &str,
    bytes: &[u8],
) -> Result<(String, String, &'static str)> {
    if bytes.is_empty() || bytes.len() > MAX_ASSET_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.assetTooLarge",
            "Attachment size must be between 1 byte and 15 MiB",
        ));
    }
    let head = &bytes[..bytes.len().min(4096)];
    let Some((mime, ext, kind)) = detect_media_mime(filename, head) else {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.unsupportedMedia",
            "Unsupported media file type",
        ));
    };
    if ext == "svg" && bytes.len() as u64 > MAX_SVG_ASSET_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.assetTooLarge",
            "SVG asset exceeds 2 MiB limit",
        ));
    }
    let folder = normalize_folder(&vault.attachment_folder).unwrap_or_else(|_| "attachments".into());
    let is_excalidraw = ext == "png" && filename.to_ascii_lowercase().ends_with(".excalidraw.png");
    let stem = if is_excalidraw {
        &filename[..filename.len() - ".excalidraw.png".len()]
    } else {
        filename.rsplit_once('.').map(|(s, _)| s).unwrap_or(filename)
    };
    let safe_stem = sanitize_filename(stem);
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let short = &uuid::Uuid::new_v4().to_string()[..6];
    let full_ext = if is_excalidraw { "excalidraw.png" } else { ext };
    let fname = format!("{safe_stem}-{stamp}-{short}.{full_ext}");
    let rel = if folder.is_empty() {
        fname
    } else {
        format!("{folder}/{fname}")
    };
    let full = resolve_in_vault(Path::new(&vault.root_path), &rel, false)?;
    atomic_write(&full, bytes)?;
    Ok((rel, mime.to_string(), kind))
}

/// Read an image asset inside the vault (supports vault-relative path, note-relative `../` path, or Obsidian basename lookup).
pub fn read_image_asset(vault: &VaultConfig, note_path: Option<&str>, asset_ref: &str) -> Result<(Vec<u8>, String)> {
    let (_, _, bytes, mime) = resolve_existing_image_asset(vault, note_path, asset_ref)?;
    Ok((bytes, mime))
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn tokenize_query(q: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            let t = buf.to_ascii_lowercase();
            if t.len() >= 2 && !out.contains(&t) {
                out.push(t);
            }
            buf.clear();
        }
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.len() == 1 {
            let s = buf[0].to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        } else if buf.len() >= 2 {
            for w in buf.windows(2) {
                let s: String = w.iter().collect();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        buf.clear();
    };

    for ch in q.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            flush_cjk(&mut cjk_buf, &mut tokens);
            ascii_buf.push(ch);
        } else if is_cjk(ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);
    tokens
}

fn build_match_snippet(body_lower: &str, fallback_excerpt: &str, q_low: &str, tokens: &[String]) -> String {
    let hit = body_lower
        .find(q_low)
        .map(|pos| (pos, q_low.chars().count()))
        .or_else(|| {
            tokens
                .iter()
                .filter_map(|tok| body_lower.find(tok.as_str()).map(|pos| (pos, tok.chars().count())))
                .min_by_key(|(pos, _)| *pos)
        });
    if let Some((pos, match_chars)) = hit {
        let chars: Vec<(usize, char)> = body_lower.char_indices().collect();
        let char_idx = chars.iter().position(|(b, _)| *b >= pos).unwrap_or(0);
        let start = char_idx.saturating_sub(28);
        let end = (char_idx + match_chars + 64).min(chars.len());
        let slice: String = chars[start..end].iter().map(|(_, c)| *c).collect();
        let clean = slice.replace('\n', " ").trim().to_string();
        if !clean.is_empty() {
            return format!(
                "{}{}{}",
                if start > 0 { "..." } else { "" },
                clean,
                if end < chars.len() { "..." } else { "" }
            );
        }
    }
    fallback_excerpt.to_string()
}

/// Zero-dependency NFC folding for macOS APFS/HFS+ NFD filenames and user search queries.
/// Composes Hangul Jamo syllables (Unicode Standard 3.12), Japanese Hiragana/Katakana
/// dakuten/handakuten, and common Latin/Cyrillic combining diacritics.
pub fn nfc_fold(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let mut out: Vec<char> = Vec::with_capacity(s.len());
    for ch in s.chars() {
        if let Some(&prev) = out.last() {
            if let Some(composed) = compose_pair(prev, ch) {
                *out.last_mut().unwrap() = composed;
                continue;
            }
        }
        out.push(ch);
    }
    out.into_iter().collect()
}

/// NFC-normalized lowercase string used for cross-platform path/title/wikilink/search matching.
pub fn nfc_lower(s: &str) -> String {
    nfc_fold(s).to_lowercase()
}

fn compose_pair(base: char, comb: char) -> Option<char> {
    let b = base as u32;
    let c = comb as u32;

    // Hangul L + V -> LV syllable (Unicode Standard section 3.12)
    if (0x1100..=0x1112).contains(&b) && (0x1161..=0x1175).contains(&c) {
        let l_idx = b - 0x1100;
        let v_idx = c - 0x1161;
        return char::from_u32(0xAC00 + (l_idx * 21 + v_idx) * 28);
    }
    // Hangul LV + T -> LVT syllable
    if (0xAC00..=0xD7A3).contains(&b) && (b - 0xAC00) % 28 == 0 && (0x11A8..=0x11C2).contains(&c) {
        return char::from_u32(b + (c - 0x11A7));
    }

    // Japanese Hiragana / Katakana combining voiced & semi-voiced marks
    match comb {
        '\u{3099}' => {
            if matches!(
                b,
                0x304B | 0x304D | 0x304F | 0x3051 | 0x3053
                    | 0x3055 | 0x3057 | 0x3059 | 0x305B | 0x305D
                    | 0x305F | 0x3061 | 0x3064 | 0x3066 | 0x3068
                    | 0x306F | 0x3072 | 0x3075 | 0x3078 | 0x307B
                    | 0x309D
                    | 0x30AB | 0x30AD | 0x30AF | 0x30B1 | 0x30B3
                    | 0x30B5 | 0x30B7 | 0x30B9 | 0x30BB | 0x30BD
                    | 0x30BF | 0x30C1 | 0x30C4 | 0x30C6 | 0x30C8
                    | 0x30CF | 0x30D2 | 0x30D5 | 0x30D8 | 0x30DB
                    | 0x30FD
            ) {
                return char::from_u32(b + 1);
            }
            return match base {
                '\u{3046}' => Some('\u{3094}'), // う + ゙ -> ゔ
                '\u{30A6}' => Some('\u{30F4}'), // ウ + ゙ -> ヴ
                '\u{30EF}' => Some('\u{30F7}'), // ワ + ゙ -> ヷ
                '\u{30F0}' => Some('\u{30F8}'), // ヰ + ゙ -> ヸ
                '\u{30F1}' => Some('\u{30F9}'), // ヱ + ゙ -> ヹ
                '\u{30F2}' => Some('\u{30FA}'), // ヲ + ゙ -> ヺ
                _ => None,
            };
        }
        '\u{309A}' => {
            if matches!(
                b,
                0x306F | 0x3072 | 0x3075 | 0x3078 | 0x307B | 0x30CF | 0x30D2 | 0x30D5 | 0x30D8 | 0x30DB
            ) {
                return char::from_u32(b + 2);
            }
            return None;
        }
        // Combining Grave Accent
        '\u{0300}' => match base {
            'A' => Some('\u{00C0}'), 'E' => Some('\u{00C8}'), 'I' => Some('\u{00CC}'),
            'O' => Some('\u{00D2}'), 'U' => Some('\u{00D9}'),
            'a' => Some('\u{00E0}'), 'e' => Some('\u{00E8}'), 'i' => Some('\u{00EC}'),
            'o' => Some('\u{00F2}'), 'u' => Some('\u{00F9}'),
            '\u{00DC}' => Some('\u{01DB}'), '\u{00FC}' => Some('\u{01DC}'),
            _ => None,
        },
        // Combining Acute Accent
        '\u{0301}' => match base {
            'A' => Some('\u{00C1}'), 'C' => Some('\u{0106}'), 'E' => Some('\u{00C9}'),
            'I' => Some('\u{00CD}'), 'L' => Some('\u{0139}'), 'N' => Some('\u{0143}'),
            'O' => Some('\u{00D3}'), 'R' => Some('\u{0154}'), 'S' => Some('\u{015A}'),
            'U' => Some('\u{00DA}'), 'Y' => Some('\u{00DD}'), 'Z' => Some('\u{0179}'),
            'a' => Some('\u{00E1}'), 'c' => Some('\u{0107}'), 'e' => Some('\u{00E9}'),
            'i' => Some('\u{00ED}'), 'l' => Some('\u{013A}'), 'n' => Some('\u{0144}'),
            'o' => Some('\u{00F3}'), 'r' => Some('\u{0155}'), 's' => Some('\u{015B}'),
            'u' => Some('\u{00FA}'), 'y' => Some('\u{00FD}'), 'z' => Some('\u{017A}'),
            '\u{00DC}' => Some('\u{01D7}'), '\u{00FC}' => Some('\u{01D8}'),
            _ => None,
        },
        // Combining Circumflex Accent
        '\u{0302}' => match base {
            'A' => Some('\u{00C2}'), 'C' => Some('\u{0108}'), 'E' => Some('\u{00CA}'),
            'G' => Some('\u{011C}'), 'H' => Some('\u{0124}'), 'I' => Some('\u{00CE}'),
            'J' => Some('\u{0134}'), 'O' => Some('\u{00D4}'), 'S' => Some('\u{015C}'),
            'U' => Some('\u{00DB}'), 'W' => Some('\u{0174}'), 'Y' => Some('\u{0176}'),
            'a' => Some('\u{00E2}'), 'c' => Some('\u{0109}'), 'e' => Some('\u{00EA}'),
            'g' => Some('\u{011D}'), 'h' => Some('\u{0125}'), 'i' => Some('\u{00EE}'),
            'j' => Some('\u{0135}'), 'o' => Some('\u{00F4}'), 's' => Some('\u{015D}'),
            'u' => Some('\u{00FB}'), 'w' => Some('\u{0175}'), 'y' => Some('\u{0177}'),
            _ => None,
        },
        // Combining Tilde
        '\u{0303}' => match base {
            'A' => Some('\u{00C3}'), 'I' => Some('\u{0128}'), 'N' => Some('\u{00D1}'),
            'O' => Some('\u{00D5}'), 'U' => Some('\u{0168}'),
            'a' => Some('\u{00E3}'), 'i' => Some('\u{0129}'), 'n' => Some('\u{00F1}'),
            'o' => Some('\u{00F5}'), 'u' => Some('\u{0169}'),
            _ => None,
        },
        // Combining Macron
        '\u{0304}' => match base {
            'A' => Some('\u{0100}'), 'E' => Some('\u{0112}'), 'I' => Some('\u{012A}'),
            'O' => Some('\u{014C}'), 'U' => Some('\u{016A}'),
            'a' => Some('\u{0101}'), 'e' => Some('\u{0113}'), 'i' => Some('\u{012B}'),
            'o' => Some('\u{014D}'), 'u' => Some('\u{016B}'),
            '\u{00DC}' => Some('\u{01D5}'), '\u{00FC}' => Some('\u{01D6}'),
            _ => None,
        },
        // Combining Breve
        '\u{0306}' => match base {
            'A' => Some('\u{0102}'), 'E' => Some('\u{0114}'), 'G' => Some('\u{011E}'),
            'I' => Some('\u{012C}'), 'O' => Some('\u{014E}'), 'U' => Some('\u{016C}'),
            'a' => Some('\u{0103}'), 'e' => Some('\u{0115}'), 'g' => Some('\u{011F}'),
            'i' => Some('\u{012D}'), 'o' => Some('\u{014F}'), 'u' => Some('\u{016D}'),
            '\u{0418}' => Some('\u{0419}'), '\u{0438}' => Some('\u{0439}'),
            _ => None,
        },
        // Combining Diaeresis
        '\u{0308}' => match base {
            'A' => Some('\u{00C4}'), 'E' => Some('\u{00CB}'), 'I' => Some('\u{00CF}'),
            'O' => Some('\u{00D6}'), 'U' => Some('\u{00DC}'), 'Y' => Some('\u{0178}'),
            'a' => Some('\u{00E4}'), 'e' => Some('\u{00EB}'), 'i' => Some('\u{00EF}'),
            'o' => Some('\u{00F6}'), 'u' => Some('\u{00FC}'), 'y' => Some('\u{00FF}'),
            '\u{0415}' => Some('\u{0401}'), '\u{0435}' => Some('\u{0451}'),
            _ => None,
        },
        // Combining Ring Above
        '\u{030A}' => match base {
            'A' => Some('\u{00C5}'), 'U' => Some('\u{016E}'),
            'a' => Some('\u{00E5}'), 'u' => Some('\u{016F}'),
            _ => None,
        },
        // Combining Caron
        '\u{030C}' => match base {
            'A' => Some('\u{01CD}'), 'C' => Some('\u{010C}'), 'D' => Some('\u{010E}'),
            'E' => Some('\u{011A}'), 'I' => Some('\u{01CF}'), 'L' => Some('\u{013D}'),
            'N' => Some('\u{0147}'), 'O' => Some('\u{01D1}'), 'R' => Some('\u{0158}'),
            'S' => Some('\u{0160}'), 'T' => Some('\u{0164}'), 'U' => Some('\u{01D3}'),
            'Z' => Some('\u{017D}'),
            'a' => Some('\u{01CE}'), 'c' => Some('\u{010D}'), 'd' => Some('\u{010F}'),
            'e' => Some('\u{011B}'), 'i' => Some('\u{01D0}'), 'l' => Some('\u{013E}'),
            'n' => Some('\u{0148}'), 'o' => Some('\u{01D2}'), 'r' => Some('\u{0159}'),
            's' => Some('\u{0161}'), 't' => Some('\u{0165}'), 'u' => Some('\u{01D4}'),
            'z' => Some('\u{017E}'),
            '\u{00DC}' => Some('\u{01D9}'), '\u{00FC}' => Some('\u{01DA}'),
            _ => None,
        },
        // Combining Cedilla
        '\u{0327}' => match base {
            'C' => Some('\u{00C7}'), 'G' => Some('\u{0122}'), 'K' => Some('\u{0136}'),
            'L' => Some('\u{013B}'), 'N' => Some('\u{0145}'), 'R' => Some('\u{0156}'),
            'S' => Some('\u{015E}'), 'T' => Some('\u{0162}'),
            'c' => Some('\u{00E7}'), 'g' => Some('\u{0123}'), 'k' => Some('\u{0137}'),
            'l' => Some('\u{013C}'), 'n' => Some('\u{0146}'), 'r' => Some('\u{0157}'),
            's' => Some('\u{015F}'), 't' => Some('\u{0163}'),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfc_fold_handles_latin_japanese_and_hangul() {
        // Latin acute & umlaut (macOS NFD -> NFC)
        assert_eq!(nfc_fold("Cafe\u{0301}"), "Caf\u{00E9}");
        assert_eq!(nfc_fold("u\u{0308}ber"), "\u{00FC}ber");
        // Japanese Hiragana/Katakana dakuten & handakuten
        assert_eq!(nfc_fold("\u{304B}\u{3099}\u{306F}\u{309A}"), "\u{304C}\u{3071}");
        assert_eq!(nfc_fold("\u{30AB}\u{3099}\u{30CF}\u{309A}"), "\u{30AC}\u{30D1}");
        // Korean Hangul Jamo L+V+T -> composed syllables (U+D55C U+AE00)
        assert_eq!(
            nfc_fold("\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}"),
            "\u{D55C}\u{AE00}"
        );
    }

    #[test]
    fn wikilink_and_search_match_across_nfd_and_nfc() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("dummy.md");
        std::fs::write(&file, "hello").unwrap();
        let md = std::fs::metadata(&file).unwrap();

        let mut idx = VaultIndex::default();
        let nfd_latin = "Notes/Cafe\u{0301}.md";
        let nfd_hangul = "Notes/\u{1112}\u{1161}\u{11AB}\u{1100}\u{1173}\u{11AF}.md";
        let nfd_jp = "Notes/\u{304B}\u{3099}\u{304F}.md";

        idx.notes.insert(
            nfd_latin.to_string(),
            index_from_raw("v1", nfd_latin, "Body about cafe\u{0301}", &md, false),
        );
        idx.notes.insert(
            nfd_hangul.to_string(),
            index_from_raw("v1", nfd_hangul, "Hangul note", &md, false),
        );
        idx.notes.insert(
            nfd_jp.to_string(),
            index_from_raw("v1", nfd_jp, "Japanese note", &md, false),
        );

        // NFC wikilinks resolve NFD paths and titles
        assert_eq!(idx.resolve_wikilink("Caf\u{00E9}").as_deref(), Some(nfd_latin));
        assert_eq!(idx.resolve_wikilink("Notes/Caf\u{00E9}").as_deref(), Some(nfd_latin));
        assert_eq!(idx.resolve_wikilink("\u{D55C}\u{AE00}").as_deref(), Some(nfd_hangul));
        assert_eq!(idx.resolve_wikilink("\u{304C}\u{304F}").as_deref(), Some(nfd_jp));

        // NFC search queries match NFD filenames/titles/bodies
        let empty = HashMap::new();
        assert_eq!(idx.search("caf\u{00E9}", &empty, 10)[0].meta.path, nfd_latin);
        assert_eq!(idx.search("\u{D55C}\u{AE00}", &empty, 10)[0].meta.path, nfd_hangul);
        assert_eq!(idx.search("\u{304C}\u{304F}", &empty, 10)[0].meta.path, nfd_jp);

        // `unlinked_mentions` excludes both self and already-linked notes across NFC/NFD path variants
        idx.notes.insert(
            "Notes/Linked.md".to_string(),
            index_from_raw(
                "v1",
                "Notes/Linked.md",
                "Links to [[Caf\u{00E9}]] and also mentions caf\u{00E9} in prose",
                &md,
                false,
            ),
        );
        idx.notes.insert(
            "Notes/Plain.md".to_string(),
            index_from_raw("v1", "Notes/Plain.md", "Mentions caf\u{00E9} without link", &md, false),
        );
        idx.rebuild_links();

        // Query using NFC path while index stores NFD path (`Notes/Cafe\u{0301}.md`)
        let mentions = idx.unlinked_mentions("Notes/Caf\u{00E9}.md", "Caf\u{00E9}");
        let sources: Vec<&str> = mentions.iter().map(|m| m.source_path.as_str()).collect();
        assert_eq!(sources, vec!["Notes/Plain.md"]);
    }
}
