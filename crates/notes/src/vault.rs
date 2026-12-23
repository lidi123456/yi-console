//! Safe vault filesystem access, in-memory indexing, wikilink/backlink resolution, CJK search, and assets.

use crate::markdown::{
    count_checks, make_etag, make_excerpt, normalize_priority, normalize_status, parse_doc,
    parse_inline_tags, parse_outline, parse_wikilinks, prop_bool, prop_string, prop_tags,
};
use crate::types::{
    BacklinkHit, FolderNode, GraphEdge, GraphNode, NoteDetail, NoteMeta, NoteSessionLink,
    OutlinkRef, OutlineHeading, ProjectCount, SearchHit, TagCount, VaultConfig, VaultGraph,
};
use anyhow::{bail, Result};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use yi_proto::{error_codes, AppError};

pub const MAX_NOTE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB safety cap for markdown files
pub const MAX_ASSET_BYTES: usize = 15 * 1024 * 1024; // 15 MiB cap for pasted/uploaded images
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

/// Normalize a vault-relative note path and allow `.md`, `.ipynb`, or `.html`/`.htm`.
pub fn ensure_note_path(rel: &str) -> Result<String> {
    let clean = normalize_rel_path(rel)?;
    if !is_note_file_name(&clean) {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidPath",
            format!("Note path must end with .md, .ipynb, or .html: {rel}"),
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

/// Return true if a filename or relative path ends with `.md`, `.ipynb`, `.html`, or `.htm` (ASCII case-insensitive).
pub fn is_note_file_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".ipynb")
        || lower.ends_with(".html")
        || lower.ends_with(".htm")
}

/// Strip a trailing `.md`, `.ipynb`, `.html`, or `.htm` suffix (ASCII case-insensitive).
pub fn strip_note_ext(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 6 && b[b.len() - 6..].eq_ignore_ascii_case(b".ipynb") {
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
    pub outlinks: Vec<OutlinkRef>,
    pub frontmatter_lines: usize,
    pub body_lower: String,
    pub title_lower: String,
    pub raw_len: u64,
    pub mtime_ms: i64,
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
    by_suffix_lower: HashMap<String, String>,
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

    /// Rebuild precomputed O(1) wikilink lookup maps from `self.notes`.
    pub fn rebuild_lookup_maps(&mut self) {
        self.by_rel_lower.clear();
        self.by_title_lower.clear();
        self.by_suffix_lower.clear();
        self.by_rel_lower.reserve(self.notes.len());
        self.by_title_lower.reserve(self.notes.len());

        // Sort keys once so case/NFC collisions pick a deterministic canonical key.
        let mut keys: Vec<&String> = self.notes.keys().collect();
        keys.sort();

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

        self.lookup_ready = true;
        self.lookup_note_count = self.notes.len();
    }

    /// Resolve a `[[target]]` reference using Obsidian's shortest-name + path convention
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
        // 3. Suffix path match (e.g. `Specs/Auth` matches `yi-console/Specs/Auth.md` or `.ipynb`)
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
            for (link, target_path) in note.outlinks.iter_mut().zip(resolved_list.into_iter()) {
                link.resolved_path = target_path.clone();
                if let Some(tp) = target_path {
                    if tp != *k {
                        backlinks.entry(tp).or_default().push(BacklinkHit {
                            source_path: k.clone(),
                            source_title: source_title.clone(),
                            line: link.line,
                            snippet: if source_excerpt.is_empty() {
                                link.raw.clone()
                            } else {
                                source_excerpt.clone()
                            },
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
                hits.push(SearchHit { meta, score, snippet });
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
        let clean = ensure_note_path(rel_path)?;
        let is_nb = crate::notebook::is_notebook_path(&clean);
        let max_bytes = if is_nb {
            crate::notebook::MAX_NOTEBOOK_BYTES
        } else {
            MAX_NOTE_BYTES
        };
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
        ))
    }

    fn build_detail_from_indexed(
        &self,
        clean: &str,
        raw: String,
        indexed: IndexedNote,
        sessions: Vec<NoteSessionLink>,
        max_inline_output_bytes: Option<usize>,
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
        let unlinked_mentions = self.unlinked_mentions(index_key, &meta.title);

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
                outlinks,
                backlinks,
                unlinked_mentions,
                frontmatter_lines: 0,
            }
        } else if crate::html::is_html_path(clean) {
            NoteDetail {
                meta,
                raw,
                body: String::new(),
                properties: indexed.properties,
                outline: indexed.outline,
                outlinks,
                backlinks,
                unlinked_mentions,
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
                outlinks,
                backlinks,
                unlinked_mentions,
                frontmatter_lines: doc.frontmatter_lines,
            }
        }
    }

    /// Find notes mentioning `target_title` in plain prose (outside code fences and `[[...]]` links)
    /// that do not already link to `target_path`.
    pub fn unlinked_mentions(&self, target_path: &str, target_title: &str) -> Vec<BacklinkHit> {
        let needle = nfc_lower(target_title.trim());
        if needle.chars().count() < 2 {
            return vec![];
        }
        let target_low = nfc_lower(target_path);
        let linked_sources: HashSet<String> = self
            .backlinks_for_path(target_path)
            .map(|list| list.iter().map(|b| nfc_lower(&b.source_path)).collect())
            .unwrap_or_default();
        let needle_is_ascii = needle.is_ascii();
        let mut out = Vec::new();
        for (src_path, note) in &self.notes {
            let src_low = nfc_lower(src_path);
            if src_low == target_low || linked_sources.contains(&src_low) {
                continue;
            }
            if !note.body_lower.contains(&needle) {
                continue;
            }
            let mut in_fence = false;
            for (idx, line) in note.body_lower.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                    in_fence = !in_fence;
                    continue;
                }
                if in_fence {
                    continue;
                }
                if let Some(pos) = find_plain_mention(line, &needle, needle_is_ascii) {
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
                        snippet,
                    });
                    break;
                }
            }
            if out.len() >= 30 {
                break;
            }
        }
        out.sort_by(|a, b| a.source_title.cmp(&b.source_title));
        out
    }

    /// Build either a full-vault or local N-hop note relation graph (nodes + deduplicated edges).
    pub fn graph(&self, focus_path: Option<&str>, depth: usize) -> VaultGraph {
        let mut adj: HashMap<String, Vec<String>> = HashMap::new();
        let mut all_edges: BTreeSet<(String, String)> = BTreeSet::new();
        for (src, note) in &self.notes {
            for link in &note.outlinks {
                if let Some(dst) = link.resolved_path.as_ref().filter(|d| *d != src && self.notes.contains_key(*d)) {
                    adj.entry(src.clone()).or_default().push(dst.clone());
                    adj.entry(dst.clone()).or_default().push(src.clone());
                    all_edges.insert((src.clone(), dst.clone()));
                }
            }
        }

        let included: HashSet<String> = if let Some(focus) = focus_path.filter(|p| self.notes.contains_key(*p)) {
            let max_depth = depth.clamp(1, 3);
            let mut visited: HashSet<String> = HashSet::new();
            let mut q: VecDeque<(String, usize)> = VecDeque::new();
            visited.insert(focus.to_string());
            q.push_back((focus.to_string(), 0));
            while let Some((cur, d)) = q.pop_front() {
                if d >= max_depth {
                    continue;
                }
                if let Some(neighbors) = adj.get(&cur) {
                    for nb in neighbors {
                        if visited.len() >= 80 {
                            break;
                        }
                        if visited.insert(nb.clone()) {
                            q.push_back((nb.clone(), d + 1));
                        }
                    }
                }
            }
            visited
        } else {
            // Cap full vault graph to the 160 most connected / recent notes to keep rendering snappy
            let mut ranked: Vec<(&String, usize, i64)> = self
                .notes
                .iter()
                .map(|(p, n)| {
                    let deg = adj.get(p).map_or(0, |v| v.len());
                    (p, deg, n.meta.updated_at)
                })
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
            ranked.into_iter().take(160).map(|(p, _, _)| p.clone()).collect()
        };

        let mut deg_in_view: HashMap<&str, usize> = HashMap::new();
        let mut edges = Vec::new();
        for (s, t) in &all_edges {
            if included.contains(s) && included.contains(t) {
                *deg_in_view.entry(s.as_str()).or_default() += 1;
                *deg_in_view.entry(t.as_str()).or_default() += 1;
                edges.push(GraphEdge {
                    source: s.clone(),
                    target: t.clone(),
                });
            }
        }

        let mut nodes: Vec<GraphNode> = included
            .iter()
            .filter_map(|p| {
                let n = self.notes.get(p)?;
                Some(GraphNode {
                    path: p.clone(),
                    title: n.meta.title.clone(),
                    folder: n.meta.folder.clone(),
                    tags: n.meta.tags.clone(),
                    status: n.meta.status.clone(),
                    link_count: deg_in_view.get(p.as_str()).copied().unwrap_or(0),
                    is_focus: focus_path == Some(p.as_str()),
                })
            })
            .collect();
        nodes.sort_by(|a, b| {
            b.is_focus
                .cmp(&a.is_focus)
                .then(b.link_count.cmp(&a.link_count))
                .then(a.title.cmp(&b.title))
        });

        VaultGraph { nodes, edges }
    }
}

/// Find `needle` in `line` outside `[[...]]` links and inline `` `...` `` spans.
fn find_plain_mention(line: &str, needle: &str, ascii_word_boundary: bool) -> Option<usize> {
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
            let is_nb = crate::notebook::is_notebook_path(&name);
            let max_bytes = if is_nb {
                crate::notebook::MAX_NOTEBOOK_BYTES
            } else {
                MAX_NOTE_BYTES
            };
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
            let max_bytes = if crate::notebook::is_notebook_path(&name) {
                crate::notebook::MAX_NOTEBOOK_BYTES
            } else {
                MAX_NOTE_BYTES
            };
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

/// Dispatch indexing for `.md` Markdown notes, `.ipynb` Jupyter notebooks, or `.html` artifacts.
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

    let (checks_done, checks_total) = count_checks(&doc.body);
    let outline = parse_outline(&doc.body, doc.frontmatter_lines);
    let outlinks = parse_wikilinks(&doc.body, doc.frontmatter_lines);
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
        outlinks,
        frontmatter_lines: doc.frontmatter_lines,
        body_lower: nfc_lower(&doc.body),
        title_lower: nfc_lower(&title),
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
