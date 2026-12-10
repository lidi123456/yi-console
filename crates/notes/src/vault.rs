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
    /// Lightweight fingerprint map for external change detection: `rel_path -> (size, mtime_ms)`
    pub fingerprint: HashMap<String, (u64, i64)>,
}

impl VaultIndex {
    /// Scan an entire vault from disk and rebuild metadata, wikilink resolution, and backlinks.
    pub fn scan(vault: &VaultConfig) -> Result<Self> {
        let root = Path::new(&vault.root_path);
        if !root.is_dir() {
            return Ok(Self::default());
        }
        let canon_root = std::fs::canonicalize(root)?;
        let mut idx = Self::default();
        walk_vault_dir(&canon_root, &canon_root, &vault.id, &vault.attachment_folder, false, &mut idx)?;
        let trash_dir = canon_root.join(".trash");
        if trash_dir.is_dir() {
            walk_vault_dir(&canon_root, &trash_dir, &vault.id, &vault.attachment_folder, true, &mut idx)?;
        }
        idx.rebuild_links();
        Ok(idx)
    }

    /// Re-scan lightweight filesystem metadata only to check whether external changes happened.
    pub fn disk_fingerprint(vault: &VaultConfig) -> HashMap<String, (u64, i64)> {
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

    /// Resolve a `[[target]]` reference using Obsidian's shortest-name + path convention.
    pub fn resolve_wikilink(&self, target: &str) -> Option<String> {
        let clean = target.trim().replace('\\', "/");
        let clean = clean.trim_matches('/');
        if clean.is_empty() {
            return None;
        }
        let with_md = if clean.ends_with(".md") {
            clean.to_string()
        } else {
            format!("{clean}.md")
        };
        // 1. Exact relative path match
        if self.notes.contains_key(&with_md) {
            return Some(with_md);
        }
        let with_md_low = with_md.to_lowercase();
        if let Some((k, _)) = self.notes.iter().find(|(k, _)| k.to_lowercase() == with_md_low) {
            return Some(k.clone());
        }
        // 2. Basename (title) match if target has no slash, preferring shortest path
        if !clean.contains('/') {
            let target_stem = clean.strip_suffix(".md").unwrap_or(clean).to_lowercase();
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
        // 3. Suffix path match (e.g. `Specs/Auth` matches `yi-console/Specs/Auth.md`)
        let suffix = format!("/{with_md_low}");
        let mut suffix_matches: Vec<&String> = self
            .notes
            .keys()
            .filter(|k| k.to_lowercase().ends_with(&suffix))
            .collect();
        suffix_matches.sort_by_key(|p| (p.len(), (*p).clone()));
        suffix_matches.first().map(|s| (*s).clone())
    }

    pub fn rebuild_links(&mut self) {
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
        let q_low = q.to_lowercase();
        let tokens = tokenize_query(q);
        let mut hits = Vec::new();
        for (path, note) in &self.notes {
            let mut score: i64 = 0;
            if note.title_lower == q_low {
                score += 120;
            } else if note.title_lower.contains(&q_low) {
                score += 70;
            }
            if path.to_lowercase().contains(&q_low) {
                score += 40;
            }
            if note.meta.tags.iter().any(|t| t.to_lowercase().contains(&q_low)) {
                score += 45;
            }
            if note
                .meta
                .project
                .as_ref()
                .is_some_and(|p| p.to_lowercase().contains(&q_low))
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
                if note.meta.tags.iter().any(|t| t.to_lowercase().contains(tok)) {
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

    pub fn detail(
        &self,
        vault: &VaultConfig,
        rel_path: &str,
        sessions: Vec<NoteSessionLink>,
    ) -> Result<NoteDetail> {
        let clean = ensure_markdown_path(rel_path)?;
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
        if md.len() as usize > MAX_NOTE_BYTES {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.tooLarge",
                "Note exceeds 2 MiB size limit",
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
        let indexed = index_from_raw(&vault.id, &clean, &raw, &md, false);
        let mut meta = indexed.meta;
        meta.sessions = sessions;
        let mut outlinks = indexed.outlinks;
        for l in &mut outlinks {
            l.resolved_path = self.resolve_wikilink(&l.target);
        }
        let backlinks = self.backlinks.get(&clean).cloned().unwrap_or_default();
        let unlinked_mentions = self.unlinked_mentions(&clean, &meta.title);
        let doc = parse_doc(&raw);
        Ok(NoteDetail {
            meta,
            raw,
            body: doc.body,
            properties: doc.properties,
            outline: indexed.outline,
            outlinks,
            backlinks,
            unlinked_mentions,
            frontmatter_lines: doc.frontmatter_lines,
        })
    }

    /// Find notes mentioning `target_title` in plain prose (outside code fences and `[[...]]` links)
    /// that do not already link to `target_path`.
    pub fn unlinked_mentions(&self, target_path: &str, target_title: &str) -> Vec<BacklinkHit> {
        let needle = target_title.trim().to_lowercase();
        if needle.chars().count() < 2 {
            return vec![];
        }
        let linked_sources: HashSet<&str> = self
            .backlinks
            .get(target_path)
            .map(|list| list.iter().map(|b| b.source_path.as_str()).collect())
            .unwrap_or_default();
        let needle_is_ascii = needle.is_ascii();
        let mut out = Vec::new();
        for (src_path, note) in &self.notes {
            if src_path == target_path || linked_sources.contains(src_path.as_str()) {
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
    let rel_low = rel_dir.to_lowercase();
    let af_low = af.to_lowercase();
    rel_low == af_low || rel_low.starts_with(&format!("{af_low}/"))
}

fn walk_vault_dir(
    canon_root: &Path,
    dir: &Path,
    vault_id: &str,
    attachment_folder: &str,
    in_trash: bool,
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
            walk_vault_dir(canon_root, &path, vault_id, attachment_folder, in_trash, idx)?;
        } else if ft.is_file() && name.to_ascii_lowercase().ends_with(".md") {
            let Ok(md) = entry.metadata() else { continue };
            if md.len() as usize > MAX_NOTE_BYTES {
                continue;
            }
            let Ok(rel_os) = path.strip_prefix(canon_root) else { continue };
            let rel = rel_os.to_string_lossy().replace('\\', "/");
            let mtime_ms = meta_mtime_ms(&md);
            idx.fingerprint.insert(rel.clone(), (md.len(), mtime_ms));
            let Ok(bytes) = std::fs::read(&path) else { continue };
            let raw = String::from_utf8_lossy(&bytes);
            let indexed = index_from_raw(vault_id, &rel, &raw, &md, in_trash);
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
    fp: &mut HashMap<String, (u64, i64)>,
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
        } else if ft.is_file() && name.to_ascii_lowercase().ends_with(".md") {
            let Ok(md) = entry.metadata() else { continue };
            if md.len() as usize > MAX_NOTE_BYTES {
                continue;
            }
            if let Ok(rel_os) = path.strip_prefix(canon_root) {
                let rel = rel_os.to_string_lossy().replace('\\', "/");
                fp.insert(rel, (md.len(), meta_mtime_ms(&md)));
            }
        }
    }
}

pub fn index_from_raw(
    vault_id: &str,
    rel_path: &str,
    raw: &str,
    md: &std::fs::Metadata,
    in_trash: bool,
) -> IndexedNote {
    let doc = parse_doc(raw);
    let mtime_ms = meta_mtime_ms(md);
    let created_ms = md
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(mtime_ms);
    let etag = make_etag(mtime_ms, raw.as_bytes());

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
        created_at: created_ms,
        updated_at: mtime_ms,
        size_bytes: md.len(),
        etag,
        sessions: vec![],
        in_trash,
    };

    IndexedNote {
        meta,
        properties: doc.properties,
        outline,
        outlinks,
        frontmatter_lines: doc.frontmatter_lines,
        body_lower: doc.body.to_lowercase(),
        title_lower: title.to_lowercase(),
        raw_len: md.len(),
        mtime_ms,
    }
}

pub fn meta_mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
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
