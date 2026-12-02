//! Optional Universal Ctags fallback provider for languages outside the built-in registry.
//!
//! Zero binary-size overhead: probes `ctags` once on demand when navigating an unrecognized
//! extension, requires Universal Ctags with JSON output (`--output-format=json`), enforces
//! strict workspace containment before passing paths, and caches parsed definitions per file
//! by `(mtime, size)`.

use super::langs::{LangRegistry, LANG_OTHER};
use super::{
    canon_clean, expand_root, is_ignored_asset, is_safe_rel, is_test_path, is_word_char, join_abs,
    line_spans, mtime_ms, norm_cmp, normalize_rel_path, read_contained_text_file_with,
    read_text_from_file, score_indexed_def, trunc_chars, utf16_col, utf16_len, workspace_cache_key,
    workspace_update_lock, DefRequest, DirHandle, IndexLookup, IndexedDef, IndexedFile,
    NavDefinitionResult, NavLocation, NavProvider, NavReferencesResult, RefRequest,
    MAX_CACHED_WORKSPACES, MAX_PREVIEW_CHARS,
};
use anyhow::Result;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_CTAGS_FILES_PER_PASS: usize = 400;
const CTAGS_BATCH_SIZE: usize = 128;
const CTAGS_CMD_TIMEOUT: Duration = Duration::from_secs(3);
const CTAGS_TOTAL_BUDGET: Duration = Duration::from_secs(4);

static CTAGS_BIN: OnceLock<Option<String>> = OnceLock::new();
static CTAGS_CACHE: Mutex<Option<(u64, HashMap<String, CtagsWorkspaceCache>)>> = Mutex::new(None);

#[derive(Default)]
struct CtagsWorkspaceCache {
    files: HashMap<String, Arc<IndexedFile>>,
    lookup: Arc<IndexLookup>,
    last_used: u64,
    registry_gen: u64,
}

impl CtagsWorkspaceCache {
    fn rebuild_lookup(&mut self) {
        let mut by_name: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        let mut paths: Vec<&String> = self.files.keys().collect();
        paths.sort();
        for p in paths {
            if let Some(f) = self.files.get(p) {
                for (idx, d) in f.defs.iter().enumerate() {
                    by_name
                        .entry(d.name.clone())
                        .or_default()
                        .push((p.clone(), idx));
                }
            }
        }
        self.lookup = Arc::new(IndexLookup {
            files: self.files.clone(),
            by_name,
        });
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawCtagsEntry {
    #[serde(rename = "_type")]
    pub(crate) entry_type: Option<String>,
    pub(crate) name: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) line: Option<usize>,
    pub(crate) kind: Option<String>,
    pub(crate) scope: Option<String>,
}

/// Detect whether Universal Ctags with JSON output support is installed on the host.
pub(crate) fn detect_universal_ctags() -> Option<&'static str> {
    CTAGS_BIN
        .get_or_init(|| {
            let candidates: &[&str] = if cfg!(windows) {
                &["ctags", "uctags"]
            } else {
                &[
                    "ctags",
                    "uctags",
                    "/opt/homebrew/bin/ctags",
                    "/usr/local/bin/ctags",
                ]
            };
            for &bin in candidates {
                if probe_ctags_binary(bin) {
                    return Some(bin.to_string());
                }
            }
            None
        })
        .as_deref()
}

fn new_ctags_command(bin: &str) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn probe_ctags_binary(bin: &str) -> bool {
    let ver = match new_ctags_command(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return false,
    };
    if !ver.contains("Universal Ctags") {
        return false;
    }
    let feats = match new_ctags_command(bin)
        .arg("--list-features")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return false,
    };
    feats
        .lines()
        .any(|l| l.split_whitespace().next() == Some("json"))
}

/// Map Universal Ctags `kind` strings to the UI's normalized symbol kinds.
pub(crate) fn normalize_ctags_kind(raw: Option<&str>) -> &'static str {
    let lower = raw.unwrap_or("").trim().to_ascii_lowercase();
    match lower.as_str() {
        "function" | "func" | "subroutine" | "procedure" | "macro" | "def" | "defn"
        | "predicate" | "target" | "rule" => "function",
        "method" | "member" | "constructor" | "destructor" | "rpc" | "operator" => "method",
        "class" | "object" | "record" => "class",
        "struct" | "structure" | "table" | "view" | "message" | "union" => "struct",
        "interface" | "trait" | "protocol" | "mixin" | "service" | "signature" => "interface",
        "enum" | "enumerator" | "enumeration" => "enum",
        "type" | "typedef" | "typealias" | "alias" => "type",
        "module" | "namespace" | "package" | "library" => "module",
        "constant" | "const" | "variable" | "var" | "field" | "property" | "define"
        | "parameter" => "const",
        "chapter" | "section" | "subsection" | "heading" => "heading",
        _ => "function",
    }
}

/// Extract the innermost container identifier from a ctags `scope` field (e.g. `A.B.C` or `A::B`).
pub(crate) fn extract_ctags_container(scope: Option<&str>) -> Option<String> {
    let raw = scope?.trim();
    if raw.is_empty() {
        return None;
    }
    let after_colons = raw
        .rsplit("::")
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or(raw);
    let last = after_colons
        .rsplit(['.', '/', ':'])
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or(after_colons)
        .trim();
    if last.is_empty() {
        None
    } else {
        Some(last.to_string())
    }
}

/// Parse one line of Universal Ctags `--output-format=json` output.
pub(crate) fn parse_ctags_json_line(line: &str) -> Option<RawCtagsEntry> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let entry: RawCtagsEntry = serde_json::from_str(trimmed).ok()?;
    if entry.entry_type.as_deref() != Some("tag") {
        return None;
    }
    if entry.name.as_deref().is_none_or(str::is_empty)
        || entry.path.as_deref().is_none_or(str::is_empty)
        || entry.line.is_none_or(|l| l == 0)
    {
        return None;
    }
    Some(entry)
}

fn find_word_byte_offset(line: &str, name: &str) -> Option<usize> {
    let mut from = 0usize;
    let step = name.chars().next().map_or(1, char::len_utf8);
    while let Some(pos) = line[from..].find(name) {
        let s = from + pos;
        let e = s + name.len();
        let before_ok = !line[..s].chars().next_back().is_some_and(is_word_char);
        let after_ok = !line[e..].chars().next().is_some_and(is_word_char);
        if before_ok && after_ok {
            return Some(s);
        }
        from = s + step;
    }
    line.find(name)
}

/// Hydrate raw ctags JSON entries for a single file using its source text to compute accurate
/// 0-based UTF-16 columns and line previews.
pub(crate) fn hydrate_ctags_defs(entries: &[RawCtagsEntry], text: &str) -> Vec<IndexedDef> {
    let lines = line_spans(text);
    let mut defs = Vec::with_capacity(entries.len());
    let mut seen: HashSet<(usize, usize, String)> = HashSet::new();

    for e in entries {
        let Some(name) = e.name.as_deref() else {
            continue;
        };
        let Some(ln) = e.line else {
            continue;
        };
        let line_text = lines.get(ln.saturating_sub(1)).copied().unwrap_or("");
        let byte_col = find_word_byte_offset(line_text, name).unwrap_or(0);
        let col = utf16_col(line_text, byte_col);
        let len = utf16_len(name);
        if !seen.insert((ln, col, name.to_string())) {
            continue;
        }
        let kind = normalize_ctags_kind(e.kind.as_deref());
        let container = extract_ctags_container(e.scope.as_deref());
        let exported = !name.starts_with('_');
        defs.push(IndexedDef {
            name: name.to_string(),
            kind,
            line: ln,
            col,
            len,
            container,
            exported,
            preview: trunc_chars(line_text, MAX_PREVIEW_CHARS),
        });
    }
    defs
}

/// Run Universal Ctags over a list of relative paths inside `work_dir` using `-L -` stdin piping
/// and a hard timeout so a slow parser can never hang a worker thread.
/// Returns `None` on spawn failure, timeout, or non-zero exit so callers never poison the cache.
fn run_ctags_batch(bin: &str, work_dir: &Path, rel_paths: &[String]) -> Option<Vec<RawCtagsEntry>> {
    if rel_paths.is_empty() {
        return Some(Vec::new());
    }
    let mut child = match new_ctags_command(bin)
        .args([
            "--options=NONE",
            "--output-format=json",
            "--fields=+nKs",
            "--sort=no",
            "-o",
            "-",
            "-L",
            "-",
        ])
        .current_dir(work_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return None,
    };

    let stdout_pipe = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf);
        }
        buf
    });

    if let Some(mut stdin) = child.stdin.take() {
        for p in rel_paths {
            if !p.contains('\n') && !p.contains('\r') {
                let _ = writeln!(stdin, "{p}");
            }
        }
    }

    let started = Instant::now();
    let exited = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() > CTAGS_CMD_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break None,
        }
    };

    let raw_bytes = reader.join().unwrap_or_default();
    if exited.is_none_or(|s| !s.success()) {
        return None;
    }
    let out_str = String::from_utf8_lossy(&raw_bytes);
    Some(out_str.lines().filter_map(parse_ctags_json_line).collect())
}

struct TempDraftDir(PathBuf);

impl Drop for TempDraftDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn create_private_temp_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(dir)
    }
}

fn extract_draft_with_ctags(bin: &str, filename: &str, draft: &str) -> Vec<IndexedDef> {
    let base = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('\\'))
        .unwrap_or("buffer.txt");
    let dir = std::env::temp_dir().join(format!("yi-ctags-{}", uuid::Uuid::new_v4()));
    if create_private_temp_dir(&dir).is_err() {
        return Vec::new();
    }
    let _guard = TempDraftDir(dir.clone());
    if std::fs::write(dir.join(base), draft).is_err() {
        return Vec::new();
    }
    let Some(entries) = run_ctags_batch(bin, &dir, &[base.to_string()]) else {
        return Vec::new();
    };
    hydrate_ctags_defs(&entries, draft)
}

fn file_ext_key(rel: &str) -> Option<String> {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    base.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty())
}

pub(crate) fn update_ctags_index(
    reg: &LangRegistry,
    bin: &str,
    root_canon: &Path,
    all_files: &[String],
    target_ext: Option<&str>,
) -> Arc<IndexLookup> {
    let root_key = format!("ctags:{}", workspace_cache_key(root_canon));
    let ws_lock = workspace_update_lock(&root_key);
    let _ws_guard = ws_lock.lock().unwrap_or_else(|e| e.into_inner());
    let reg_gen = reg.generation;

    let existing: HashMap<String, Arc<IndexedFile>> = {
        let mut guard = CTAGS_CACHE.lock().unwrap();
        let (_, cache) = guard.get_or_insert_with(|| (0, HashMap::new()));
        cache
            .get(&root_key)
            .map(|ws| {
                if ws.registry_gen == reg_gen {
                    ws.files.clone()
                } else {
                    ws.files
                        .iter()
                        .filter(|(k, _)| LangRegistry::is_other(&reg.lang_for_path(k)))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                }
            })
            .unwrap_or_default()
    };

    let Some(root_handle) = DirHandle::open_root(root_canon) else {
        return Arc::default();
    };

    let mut candidates: Vec<&str> = all_files
        .iter()
        .map(String::as_str)
        .filter(|rel| {
            is_safe_rel(rel)
                && !is_ignored_asset(rel)
                && LangRegistry::is_other(&reg.lang_for_path(rel))
                && !rel.contains('\n')
                && !rel.contains('\r')
        })
        .collect();

    if let Some(ext) = target_ext {
        candidates.retain(|rel| file_ext_key(rel).as_deref() == Some(ext));
    }
    candidates.truncate(MAX_CTAGS_FILES_PER_PASS);

    let mut live_set = HashSet::with_capacity(candidates.len());
    let mut to_parse: Vec<(String, i64, u64, String)> = Vec::new();
    let started = Instant::now();

    for rel in candidates {
        // Verify containment via handle AND reject symlinks so ctags itself cannot traverse links outside root.
        let full = root_canon.join(rel);
        let Ok(sym_meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !sym_meta.file_type().is_file() {
            continue;
        }
        let Some((file, meta)) = root_handle.open_contained(root_canon, rel) else {
            continue;
        };
        live_set.insert(rel.to_string());
        let mt = mtime_ms(&meta);
        let sz = meta.len();
        if existing
            .get(rel)
            .is_some_and(|prev| prev.mtime == mt && prev.size == sz)
        {
            continue;
        }
        if started.elapsed() > CTAGS_TOTAL_BUDGET {
            continue;
        }
        let Some(text) = read_text_from_file(file) else {
            continue;
        };
        to_parse.push((rel.to_string(), mt, sz, text));
    }

    let mut updated: Vec<(String, Arc<IndexedFile>)> = Vec::new();
    for chunk in to_parse.chunks(CTAGS_BATCH_SIZE) {
        if started.elapsed() > CTAGS_TOTAL_BUDGET {
            break;
        }
        let batch_paths: Vec<String> = chunk.iter().map(|(r, _, _, _)| r.clone()).collect();
        let allowed: HashSet<String> = batch_paths.iter().map(|p| norm_cmp(p)).collect();
        let Some(entries) = run_ctags_batch(bin, root_canon, &batch_paths) else {
            // Do not cache empty definitions on spawn failure, timeout, or non-zero exit.
            break;
        };

        let mut by_file: HashMap<String, Vec<RawCtagsEntry>> = HashMap::new();
        for e in entries {
            let Some(ref raw_p) = e.path else { continue };
            let rel = normalize_rel_path(root_canon, None, raw_p);
            if !rel.is_empty() && allowed.contains(&norm_cmp(&rel)) {
                by_file.entry(norm_cmp(&rel)).or_default().push(e);
            }
        }
        for (rel, mt, sz, text) in chunk {
            let file_entries = by_file.remove(&norm_cmp(rel)).unwrap_or_default();
            let defs = hydrate_ctags_defs(&file_entries, text);
            updated.push((
                rel.clone(),
                Arc::new(IndexedFile {
                    mtime: *mt,
                    size: *sz,
                    lang: Arc::from(LANG_OTHER),
                    defs,
                }),
            ));
        }
    }

    let mut guard = CTAGS_CACHE.lock().unwrap();
    let (seq, cache) = guard.get_or_insert_with(|| (0, HashMap::new()));
    *seq += 1;
    let now_seq = *seq;

    let was_evicted = !cache.contains_key(&root_key);
    if was_evicted && cache.len() >= MAX_CACHED_WORKSPACES {
        if let Some(oldest_k) = cache
            .iter()
            .min_by_key(|(_, v)| v.last_used)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_k);
        }
    }

    let ws = cache.entry(root_key).or_default();
    ws.last_used = now_seq;
    let gen_changed = ws.registry_gen != reg_gen;
    ws.registry_gen = reg_gen;

    if was_evicted {
        for (rel, indexed) in existing {
            if live_set.contains(&rel) {
                ws.files.entry(rel).or_insert(indexed);
            }
        }
    }

    let mut changed = !updated.is_empty() || gen_changed;
    for (rel, indexed) in updated {
        ws.files.insert(rel, indexed);
    }

    // Drop deleted files and files whose extensions are now claimed by configured languages.
    let all_set: HashSet<&str> = all_files.iter().map(String::as_str).collect();
    let before = ws.files.len();
    ws.files.retain(|k, _| {
        all_set.contains(k.as_str()) && LangRegistry::is_other(&reg.lang_for_path(k))
    });
    if ws.files.len() != before {
        changed = true;
    }

    if changed || was_evicted || (ws.lookup.by_name.is_empty() && !ws.files.is_empty()) {
        ws.rebuild_lookup();
    }
    ws.lookup.clone()
}

#[cfg(test)]
pub(crate) fn seed_ctags_cache_for_test(
    root_canon: &Path,
    registry_gen: u64,
    files: HashMap<String, Arc<IndexedFile>>,
) {
    let root_key = format!("ctags:{}", workspace_cache_key(root_canon));
    let mut guard = CTAGS_CACHE.lock().unwrap();
    let (seq, cache) = guard.get_or_insert_with(|| (0, HashMap::new()));
    *seq += 1;
    let mut ws = CtagsWorkspaceCache {
        files,
        lookup: Arc::default(),
        last_used: *seq,
        registry_gen,
    };
    ws.rebuild_lookup();
    cache.insert(root_key, ws);
}

pub(crate) struct CtagsFallbackProvider;

impl CtagsFallbackProvider {
    pub(crate) fn is_available() -> bool {
        detect_universal_ctags().is_some()
    }

    /// Look up cached/fresh ctags definitions for one unrecognized (`"other"`) file (used by `scan_references`).
    pub(crate) fn definitions_for_file(
        root_dir: &Path,
        rel: &str,
        content_override: Option<&str>,
    ) -> Vec<IndexedDef> {
        let Some(bin) = detect_universal_ctags() else {
            return Vec::new();
        };
        if let Some(draft) = content_override {
            return extract_draft_with_ctags(bin, rel, draft);
        }
        let root_canon = canon_clean(root_dir).unwrap_or_else(|| root_dir.to_path_buf());
        let Some(root_handle) = DirHandle::open_root(&root_canon) else {
            return Vec::new();
        };
        let full = root_canon.join(rel);
        if !std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_file()) {
            return Vec::new();
        }
        let Some(text) = read_contained_text_file_with(&root_canon, &root_handle, &full) else {
            return Vec::new();
        };
        let Some(entries) = run_ctags_batch(bin, &root_canon, &[rel.to_string()]) else {
            return Vec::new();
        };
        hydrate_ctags_defs(&entries, &text)
    }
}

impl NavProvider for CtagsFallbackProvider {
    fn name(&self) -> &'static str {
        "ctags"
    }

    fn definition(&self, req: &DefRequest) -> Result<NavDefinitionResult> {
        let symbol = req.symbol.as_deref().unwrap_or("").trim();
        let Some(bin) = detect_universal_ctags() else {
            return Ok(NavDefinitionResult {
                provider: self.name().into(),
                kind: "symbol".into(),
                query: symbol.to_string(),
                at_definition: false,
                locations: Vec::new(),
            });
        };
        if symbol.is_empty() {
            return Ok(NavDefinitionResult {
                provider: self.name().into(),
                kind: "symbol".into(),
                query: String::new(),
                at_definition: false,
                locations: Vec::new(),
            });
        }

        let raw_root = crate::paths::expand(&req.root);
        let root_dir = expand_root(&req.root)?;
        let cur_rel = normalize_rel_path(&root_dir, Some(&raw_root), &req.path);
        let cur_ext = file_ext_key(&cur_rel);
        let reg = super::langs::active_registry();
        let all_files = crate::fsapi::file_list(&root_dir);
        let lookup = update_ctags_index(&reg, bin, &root_dir, &all_files, cur_ext.as_deref());

        let has_draft = req.content.is_some();
        let cur_defs = if let Some(ref draft) = req.content {
            extract_draft_with_ctags(bin, &cur_rel, draft)
        } else if !cur_rel.is_empty() {
            lookup
                .files
                .get(&cur_rel)
                .map(|f| f.defs.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let overlaps_cursor = |d: &IndexedDef| {
            d.name == symbol && d.line == req.line && req.col >= d.col && req.col <= d.col + d.len
        };
        let at_definition = cur_defs.iter().any(overlaps_cursor);
        let caller_is_test = is_test_path(&cur_rel);
        let effective_container = req
            .container
            .as_deref()
            .filter(|c| !c.is_empty() && !matches!(*c, "this" | "self" | "Self"));

        let mut best_by_site: HashMap<(String, usize), NavLocation> = HashMap::new();
        let mut record_loc = |loc: NavLocation| {
            let key = (norm_cmp(&loc.abs_path), loc.line);
            match best_by_site.get_mut(&key) {
                Some(prev) if prev.score >= loc.score => {}
                Some(prev) => *prev = loc,
                None => {
                    best_by_site.insert(key, loc);
                }
            }
        };

        // Same-file definitions from live draft or index
        for def in cur_defs.iter().filter(|d| d.name == symbol) {
            if at_definition && overlaps_cursor(def) {
                continue;
            }
            record_loc(NavLocation {
                path: cur_rel.clone(),
                abs_path: join_abs(&root_dir, &cur_rel),
                line: def.line,
                col: def.col,
                len: def.len,
                end_line: None,
                kind: def.kind.into(),
                symbol: def.name.clone(),
                container: def.container.clone(),
                preview: def.preview.clone(),
                score: 1400,
                source: "same-file".into(),
            });
        }

        // Workspace ctags index matches
        for (rel, _, def) in lookup.query(symbol) {
            if has_draft && !cur_rel.is_empty() && norm_cmp(&rel) == norm_cmp(&cur_rel) {
                continue;
            }
            if at_definition && norm_cmp(&rel) == norm_cmp(&cur_rel) && overlaps_cursor(&def) {
                continue;
            }
            let same_ext = cur_ext.is_none() || file_ext_key(&rel) == cur_ext;
            let score = score_indexed_def(
                &rel,
                &cur_rel,
                same_ext,
                caller_is_test,
                effective_container,
                &def,
            );
            record_loc(NavLocation {
                abs_path: join_abs(&root_dir, &rel),
                path: rel,
                line: def.line,
                col: def.col,
                len: def.len,
                end_line: None,
                kind: def.kind.into(),
                symbol: def.name,
                container: def.container,
                preview: def.preview,
                score,
                source: "ctags".into(),
            });
        }

        let mut locations: Vec<NavLocation> = best_by_site.into_values().collect();
        locations.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.line.cmp(&b.line))
        });
        locations.truncate(req.limit);

        Ok(NavDefinitionResult {
            provider: self.name().into(),
            kind: "symbol".into(),
            query: symbol.to_string(),
            at_definition,
            locations,
        })
    }

    fn references(&self, req: &RefRequest) -> Result<NavReferencesResult> {
        // References always run through the streaming workspace scanner in `mod.rs`.
        super::find_references(self.name(), req)
    }
}
