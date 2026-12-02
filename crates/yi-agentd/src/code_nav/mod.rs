//! Workspace code navigation: go-to-definition, import/path resolution, and references lookup.
//! Designed behind a `NavProvider` trait: built-in declarative multi-language engine plus an
//! optional Universal Ctags fallback provider (and ready for optional LSP providers later).

mod ctags;
mod imports;
mod langs;
#[cfg(test)]
mod tests;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

use ctags::CtagsFallbackProvider;
use imports::{
    find_declarative_import_targets, find_js_import_for_symbol, find_lua_import_targets,
    find_py_import_targets, find_rust_use_targets, parse_path_and_line, resolve_import_specifier,
    resolve_js_reexport_chain, ModuleImportTarget,
};
use langs::{
    active_registry, extract_definitions, find_enclosing_container, is_import_line,
    resolve_visible_local_bindings, LangId, LangRegistry, LANG_CSS, LANG_JSTS, LANG_LUA,
    LANG_PYTHON, LANG_RUST,
};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_PREVIEW_CHARS: usize = 200;
const MAX_CONTEXT_CHARS: usize = 260;
pub(crate) const MAX_CACHED_WORKSPACES: usize = 4;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefRequest {
    pub root: String,
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_line")]
    pub line: usize,
    /// 0-based UTF-16 code-unit column within `line`.
    #[serde(default)]
    pub col: usize,
    pub symbol: Option<String>,
    pub kind: Option<String>,
    pub path_text: Option<String>,
    pub container: Option<String>,
    pub content: Option<String>,
    #[serde(default = "default_def_limit")]
    pub limit: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefRequest {
    pub root: String,
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_line")]
    pub line: usize,
    /// 0-based UTF-16 code-unit column within `line`.
    #[serde(default)]
    pub col: usize,
    pub symbol: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub include_declaration: bool,
    #[serde(default = "default_ctx_lines")]
    pub context_lines: usize,
    #[serde(default = "default_ref_limit")]
    pub limit: usize,
}

fn default_line() -> usize {
    1
}
fn default_def_limit() -> usize {
    30
}
fn default_ctx_lines() -> usize {
    3
}
fn default_ref_limit() -> usize {
    200
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NavLocation {
    pub path: String,
    pub abs_path: String,
    pub line: usize,
    pub col: usize,
    pub len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    pub kind: String,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub preview: String,
    pub score: i32,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavDefinitionResult {
    pub provider: String,
    pub kind: String,
    pub query: String,
    pub at_definition: bool,
    pub locations: Vec<NavLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavReferenceHit {
    pub path: String,
    pub abs_path: String,
    pub line: usize,
    pub col: usize,
    pub len: usize,
    pub text: String,
    pub is_definition: bool,
    pub context_start_line: usize,
    pub context: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavReferencesResult {
    pub provider: String,
    pub symbol: String,
    pub truncated: bool,
    pub total_files: usize,
    pub total_hits: usize,
    pub hits: Vec<NavReferenceHit>,
}

/// Provider interface for code navigation backends (built-in engine, optional ctags fallback, or future LSP adapters).
pub trait NavProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn definition(&self, req: &DefRequest) -> Result<NavDefinitionResult>;
    fn references(&self, req: &RefRequest) -> Result<NavReferencesResult>;
}

pub struct BuiltinNavProvider;

impl NavProvider for BuiltinNavProvider {
    fn name(&self) -> &'static str {
        "builtin"
    }

    fn definition(&self, req: &DefRequest) -> Result<NavDefinitionResult> {
        resolve_definition(self.name(), req)
    }

    fn references(&self, req: &RefRequest) -> Result<NavReferencesResult> {
        find_references(self.name(), req)
    }
}

pub fn definition(req: DefRequest) -> Result<Value> {
    let mut res = BuiltinNavProvider.definition(&req)?;
    let is_path_req = req.kind.as_deref() == Some("path")
        || (req.kind.as_deref().unwrap_or("auto") == "auto"
            && req
                .path_text
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()));
    let reg = active_registry();
    if !is_path_req
        && LangRegistry::is_other(&reg.lang_for_path(&req.path))
        && CtagsFallbackProvider::is_available()
    {
        if let Ok(ctags_res) = CtagsFallbackProvider.definition(&req) {
            if ctags_res.at_definition || !ctags_res.locations.is_empty() {
                if res.locations.is_empty() {
                    res = ctags_res;
                } else {
                    // Prefer same-extension ctags matches over cross-language builtin hits.
                    let mut merged: HashMap<(String, usize), NavLocation> = HashMap::new();
                    for mut loc in res.locations {
                        loc.score = loc.score.min(350);
                        merged.insert((norm_cmp(&loc.abs_path), loc.line), loc);
                    }
                    for loc in ctags_res.locations {
                        let key = (norm_cmp(&loc.abs_path), loc.line);
                        match merged.get_mut(&key) {
                            Some(prev) if prev.score >= loc.score => {}
                            Some(prev) => *prev = loc,
                            None => {
                                merged.insert(key, loc);
                            }
                        }
                    }
                    let mut locs: Vec<NavLocation> = merged.into_values().collect();
                    locs.sort_by(|a, b| {
                        b.score
                            .cmp(&a.score)
                            .then_with(|| a.path.cmp(&b.path))
                            .then_with(|| a.line.cmp(&b.line))
                    });
                    locs.truncate(req.limit);
                    res = NavDefinitionResult {
                        provider: "ctags".into(),
                        kind: ctags_res.kind,
                        query: ctags_res.query,
                        at_definition: res.at_definition || ctags_res.at_definition,
                        locations: locs,
                    };
                }
            }
        }
    }
    Ok(serde_json::to_value(res)?)
}

pub fn references(req: RefRequest) -> Result<Value> {
    let res = BuiltinNavProvider.references(&req)?;
    Ok(serde_json::to_value(res)?)
}

// ---------- Workspace index & caching ----------

#[derive(Debug, Clone)]
pub(crate) struct IndexedDef {
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    pub(crate) line: usize,
    pub(crate) col: usize,
    pub(crate) len: usize,
    pub(crate) container: Option<String>,
    pub(crate) exported: bool,
    pub(crate) preview: String,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedFile {
    pub(crate) mtime: i64,
    pub(crate) size: u64,
    pub(crate) lang: LangId,
    pub(crate) defs: Vec<IndexedDef>,
}

/// Immutable name lookup over one workspace's indexed files. Callers keep the `Arc` returned by
/// `update_workspace_index`, so another workspace evicting this one from `INDEX_CACHE` between the
/// update and the query cannot empty the results.
#[derive(Default)]
pub(crate) struct IndexLookup {
    pub(crate) files: HashMap<String, Arc<IndexedFile>>,
    pub(crate) by_name: HashMap<String, Vec<(String, usize)>>,
}

impl IndexLookup {
    pub(crate) fn query(&self, symbol: &str) -> Vec<(String, LangId, IndexedDef)> {
        let Some(hits) = self.by_name.get(symbol) else {
            return Vec::new();
        };
        hits.iter()
            .filter_map(|(rel, idx)| {
                let f = self.files.get(rel)?;
                let d = f.defs.get(*idx)?;
                Some((rel.clone(), f.lang.clone(), d.clone()))
            })
            .collect()
    }
}

#[derive(Default)]
struct WorkspaceIndex {
    files: HashMap<String, Arc<IndexedFile>>,
    lookup: Arc<IndexLookup>,
    last_used: u64,
    registry_gen: u64,
}

impl WorkspaceIndex {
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

pub(crate) struct IndexedWorkspace {
    pub(crate) files: Vec<String>,
    pub(crate) lookup: Arc<IndexLookup>,
}

static INDEX_CACHE: Mutex<Option<(u64, HashMap<String, WorkspaceIndex>)>> = Mutex::new(None);
static WORKSPACE_UPDATE_LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();

pub(crate) fn workspace_cache_key(root_canon: &Path) -> String {
    norm_slashes(&root_canon.display().to_string())
        .trim_end_matches('/')
        .to_string()
}

pub(crate) fn workspace_update_lock(root_key: &str) -> Arc<Mutex<()>> {
    let map_mutex = WORKSPACE_UPDATE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, w| w.strong_count() > 0);
    if let Some(existing) = map.get(root_key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(root_key.to_string(), Arc::downgrade(&lock));
    lock
}

// ---------- Path safety & filesystem handle containment ----------

#[cfg(any(windows, test))]
pub(crate) fn path_strictly_under(root: &Path, candidate: &Path) -> bool {
    let mut root_comps = root.components();
    let mut cand_comps = candidate.components();
    for rc in root_comps.by_ref() {
        if cand_comps.next() != Some(rc) {
            return false;
        }
    }
    cand_comps.next().is_some()
}

pub(crate) fn canon_clean(p: &Path) -> Option<PathBuf> {
    p.canonicalize()
        .ok()
        .map(|c| PathBuf::from(crate::fsapi::strip_verbatim(&c.display().to_string())))
}

pub(crate) fn expand_root(raw: &str) -> Result<PathBuf> {
    let p = crate::paths::expand(raw);
    let canon = canon_clean(&p).unwrap_or(p);
    if !canon.is_dir() {
        bail!(
            yi_proto::AppError::coded(
                yi_proto::error_codes::NOT_FOUND,
                "nav.dirNotFound",
                format!("Directory not found: {}", canon.display()),
            )
            .param("path", canon.display().to_string())
        );
    }
    Ok(canon)
}

pub(crate) fn norm_slashes(p: &str) -> String {
    if cfg!(windows) {
        p.replace('\\', "/")
    } else {
        p.to_string()
    }
}

pub(crate) fn norm_cmp(p: &str) -> String {
    let s = norm_slashes(p).trim_end_matches('/').to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

pub(crate) fn is_safe_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\0') {
        return false;
    }
    if cfg!(windows) {
        !rel.starts_with('/')
            && !rel.starts_with('\\')
            && !rel.contains(':')
            && rel
                .split(['/', '\\'])
                .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
    } else {
        !rel.starts_with('/')
            && rel
                .split('/')
                .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
    }
}

pub(crate) fn canonical_contained_path(
    root_canon: &Path,
    candidate: &Path,
) -> Option<(PathBuf, String)> {
    let canon = canon_clean(candidate)?;
    if !canon.is_file() || !canon.starts_with(root_canon) {
        return None;
    }
    let rel = norm_slashes(&canon.strip_prefix(root_canon).ok()?.to_string_lossy());
    Some((canon, rel))
}

pub(crate) fn normalize_rel_path(root_canon: &Path, raw_root: Option<&Path>, path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let stripped = crate::fsapi::strip_verbatim(path);
    let p_str = norm_slashes(&stripped);
    let p_cmp = norm_cmp(&p_str);
    for base in [Some(root_canon), raw_root].into_iter().flatten() {
        let root_str = norm_slashes(&crate::fsapi::strip_verbatim(&base.display().to_string()))
            .trim_end_matches('/')
            .to_string();
        let root_cmp = norm_cmp(&root_str);
        if p_cmp == root_cmp {
            return String::new();
        }
        let prefix = format!("{root_cmp}/");
        if p_cmp.starts_with(&prefix) && p_str.is_char_boundary(root_str.len() + 1) {
            let rel = &p_str[root_str.len() + 1..];
            return if is_safe_rel(rel) {
                rel.to_string()
            } else {
                String::new()
            };
        }
    }
    let p_path = Path::new(&stripped);
    if p_path.is_absolute() {
        return canonical_contained_path(root_canon, p_path)
            .map(|(_, rel)| rel)
            .unwrap_or_default();
    }
    let rel = p_str.trim_start_matches("./");
    if is_safe_rel(rel) {
        rel.to_string()
    } else {
        String::new()
    }
}

pub(crate) fn join_abs(root: &Path, rel: &str) -> String {
    let mut pb = root.to_path_buf();
    #[cfg(windows)]
    for seg in rel.split(['/', '\\']).filter(|s| !s.is_empty() && *s != ".") {
        pb.push(seg);
    }
    #[cfg(not(windows))]
    for seg in rel.split('/').filter(|s| !s.is_empty() && *s != ".") {
        pb.push(seg);
    }
    crate::fsapi::strip_verbatim(&pb.display().to_string())
}

pub(crate) fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn is_ignored_asset(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        name,
        "package-lock.json"
            | "cargo.lock"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lockb"
            | "composer.lock"
    ) {
        return true;
    }
    lower.ends_with(".min.js")
        || lower.ends_with(".min.css")
        || lower.ends_with(".map")
        || lower.ends_with(".lock")
        || lower.ends_with(".wasm")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
        || lower.ends_with(".ico")
        || lower.ends_with(".pdf")
}

pub(crate) fn is_test_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.contains("/__tests__/")
        || lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.py")
        || lower.ends_with("_spec.lua")
        || lower.ends_with("_test.lua")
        || lower.contains(".test.")
        || lower.contains(".spec.")
}

pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

pub(crate) fn trunc_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(crate) fn trunc_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(crate) fn line_spans(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.is_empty() {
        lines.push("");
    }
    lines
}

pub(crate) fn read_text_from_file(mut file: std::fs::File) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    if buf.iter().take(8000).any(|&b| b == 0) {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(unix)]
fn unix_dir_open_flags() -> libc::c_int {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    {
        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC
    }
    #[cfg(all(
        not(any(target_os = "linux", target_os = "android", target_os = "freebsd")),
        any(
            target_vendor = "apple",
            target_os = "netbsd",
            target_os = "solaris",
            target_os = "illumos"
        )
    ))]
    {
        libc::O_SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_vendor = "apple",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "illumos"
    )))]
    {
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC
    }
}

#[cfg(unix)]
pub(crate) struct DirHandle(std::os::unix::io::OwnedFd);

#[cfg(unix)]
impl DirHandle {
    pub(crate) fn open_root(root_canon: &Path) -> Option<Self> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
        use std::path::Component;

        if !root_canon.is_absolute() {
            return None;
        }
        let dir_flags = unix_dir_open_flags();
        let slash = std::ffi::CString::new("/").ok()?;
        let root_fd = unsafe { libc::open(slash.as_ptr(), dir_flags) };
        if root_fd < 0 {
            return None;
        }
        let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
        for comp in root_canon.components() {
            match comp {
                Component::RootDir => continue,
                Component::Normal(seg) => {
                    let cstr = std::ffi::CString::new(seg.as_bytes()).ok()?;
                    let fd = unsafe {
                        libc::openat(cur.as_raw_fd(), cstr.as_ptr(), dir_flags | libc::O_NOFOLLOW)
                    };
                    if fd < 0 {
                        return None;
                    }
                    cur = unsafe { OwnedFd::from_raw_fd(fd) };
                }
                Component::CurDir | Component::ParentDir | Component::Prefix(_) => return None,
            }
        }
        Some(Self(cur))
    }

    fn open_rel_nofollow(&self, rel: &str) -> std::result::Result<std::fs::File, Option<i32>> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
        use std::path::Component;

        let mut comps: Vec<&std::ffi::OsStr> = Vec::new();
        for comp in Path::new(rel).components() {
            match comp {
                Component::Normal(seg) => comps.push(seg),
                Component::CurDir => continue,
                Component::RootDir | Component::ParentDir | Component::Prefix(_) => {
                    return Err(None)
                }
            }
        }
        if comps.is_empty() {
            return Err(None);
        }
        let dir_flags = unix_dir_open_flags() | libc::O_NOFOLLOW;
        let mut dir_holder: Option<OwnedFd> = None;
        for comp in &comps[..comps.len() - 1] {
            let parent_fd = dir_holder
                .as_ref()
                .map_or(self.0.as_raw_fd(), |f| f.as_raw_fd());
            let cstr = std::ffi::CString::new(comp.as_bytes()).map_err(|_| None)?;
            let fd = unsafe { libc::openat(parent_fd, cstr.as_ptr(), dir_flags) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().raw_os_error());
            }
            dir_holder = Some(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let parent_fd = dir_holder
            .as_ref()
            .map_or(self.0.as_raw_fd(), |f| f.as_raw_fd());
        let last = std::ffi::CString::new(comps[comps.len() - 1].as_bytes()).map_err(|_| None)?;
        let fd = unsafe {
            libc::openat(
                parent_fd,
                last.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error());
        }
        Ok(std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub(crate) fn open_contained(
        &self,
        root_canon: &Path,
        rel: &str,
    ) -> Option<(std::fs::File, std::fs::Metadata)> {
        let file = match self.open_rel_nofollow(rel) {
            Ok(f) => f,
            Err(Some(err)) if err == libc::ELOOP || err == libc::ENOTDIR => {
                let (_, resolved_rel) =
                    canonical_contained_path(root_canon, &root_canon.join(rel))?;
                if !is_safe_rel(&resolved_rel) {
                    return None;
                }
                self.open_rel_nofollow(&resolved_rel).ok()?
            }
            Err(_) => return None,
        };
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return None;
        }
        Some((file, meta))
    }
}

#[cfg(windows)]
fn handle_final_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED,
    };

    let h = file.as_raw_handle() as _;
    let mut buf = vec![0u16; 260];
    loop {
        let len = unsafe {
            GetFinalPathNameByHandleW(h, buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED)
        };
        if len == 0 {
            return None;
        }
        let len = len as usize;
        if len < buf.len() {
            return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])));
        }
        buf.resize(len + 1, 0);
    }
}

#[cfg(windows)]
fn open_dir_handle(path: &Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()
}

#[cfg(windows)]
pub(crate) struct DirHandle {
    root_final: PathBuf,
}

#[cfg(windows)]
impl DirHandle {
    pub(crate) fn open_root(root_canon: &Path) -> Option<Self> {
        let root_dir = open_dir_handle(root_canon)?;
        let root_final = handle_final_path(&root_dir)?;
        Some(Self { root_final })
    }

    pub(crate) fn open_contained(
        &self,
        root_canon: &Path,
        rel: &str,
    ) -> Option<(std::fs::File, std::fs::Metadata)> {
        if !is_safe_rel(rel) {
            return None;
        }
        let file = std::fs::File::open(root_canon.join(rel)).ok()?;
        let final_path = handle_final_path(&file)?;
        if !path_strictly_under(&self.root_final, &final_path) {
            return None;
        }
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return None;
        }
        Some((file, meta))
    }
}

pub(crate) fn read_contained_text_file_with(
    root_canon: &Path,
    dir: &DirHandle,
    candidate: &Path,
) -> Option<String> {
    let (_, rel) = canonical_contained_path(root_canon, candidate)?;
    let (file, _) = dir.open_contained(root_canon, &rel)?;
    read_text_from_file(file)
}

pub(crate) fn read_contained_text_file(root_canon: &Path, candidate: &Path) -> Option<String> {
    let root_clean = canon_clean(root_canon).unwrap_or_else(|| root_canon.to_path_buf());
    let dir = DirHandle::open_root(&root_clean)?;
    read_contained_text_file_with(&root_clean, &dir, candidate)
}

pub(crate) fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub(crate) fn utf16_col(line: &str, byte_idx: usize) -> usize {
    line[..byte_idx].encode_utf16().count()
}

pub(crate) fn utf16_col_to_byte(line: &str, target_col: usize) -> usize {
    let mut acc = 0usize;
    for (idx, ch) in line.char_indices() {
        if acc >= target_col {
            return idx;
        }
        acc += ch.len_utf16();
    }
    line.len()
}

pub(crate) fn contains_whole_word(text: &str, word: &str) -> bool {
    let mut from = 0usize;
    while let Some(pos) = text[from..].find(word) {
        let s = from + pos;
        let e = s + word.len();
        let b_ok = !text[..s].chars().next_back().is_some_and(is_word_char);
        let a_ok = !text[e..].chars().next().is_some_and(is_word_char);
        if b_ok && a_ok {
            return true;
        }
        from = s + word.chars().next().map_or(1, char::len_utf8);
    }
    false
}

pub(crate) fn shared_dir_depth(a: &str, b: &str) -> usize {
    let pa: Vec<&str> = a
        .rsplit_once('/')
        .map_or("", |(d, _)| d)
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let pb: Vec<&str> = b
        .rsplit_once('/')
        .map_or("", |(d, _)| d)
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    pa.iter().zip(pb.iter()).take_while(|(x, y)| x == y).count()
}

pub(crate) fn same_dir(a: &str, b: &str) -> bool {
    let da = a.rsplit_once('/').map_or("", |(d, _)| d);
    let db = b.rsplit_once('/').map_or("", |(d, _)| d);
    !da.is_empty() && norm_cmp(da) == norm_cmp(db)
}

pub(crate) fn top_package(rel: &str) -> &str {
    rel.split('/').next().unwrap_or("")
}

pub(crate) fn score_indexed_def(
    rel: &str,
    cur_rel: &str,
    same_lang: bool,
    caller_is_test: bool,
    effective_container: Option<&str>,
    def: &IndexedDef,
) -> i32 {
    let mut score: i32 = if !same_lang {
        300
    } else if same_dir(rel, cur_rel) {
        800
    } else if !cur_rel.is_empty() && top_package(rel) == top_package(cur_rel) && def.exported {
        720
    } else if def.exported {
        640
    } else {
        540
    };

    score += (shared_dir_depth(rel, cur_rel) as i32 * 8).min(30);
    if !caller_is_test {
        score += if is_test_path(rel) { -35 } else { 35 };
    }
    if let Some(cont) = effective_container {
        let c_low = cont.to_ascii_lowercase();
        if let Some(dc) = def.container.as_deref() {
            let dc_low = dc.to_ascii_lowercase();
            if dc == cont {
                score += 240;
            } else if dc_low == c_low || dc_low.ends_with(&c_low) || dc_low.contains(&c_low) {
                score += 150;
            }
        }
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem.eq_ignore_ascii_case(cont) {
            score += 220;
        }
        if def.kind == "method" {
            score += 40;
        }
    } else if matches!(
        def.kind,
        "function" | "class" | "struct" | "interface" | "type" | "enum"
    ) {
        score += 20;
    }
    score
}

#[cfg(test)]
pub(crate) fn update_workspace_index(root_dir: &Path) -> IndexedWorkspace {
    let reg = active_registry();
    update_workspace_index_with_reg(&reg, root_dir, || {})
}

#[cfg(test)]
pub(crate) fn update_workspace_index_inner(
    root_dir: &Path,
    on_after_snapshot: impl FnOnce(),
) -> IndexedWorkspace {
    let reg = active_registry();
    update_workspace_index_with_reg(&reg, root_dir, on_after_snapshot)
}

pub(crate) fn update_workspace_index_with_reg(
    reg: &LangRegistry,
    root_dir: &Path,
    on_after_snapshot: impl FnOnce(),
) -> IndexedWorkspace {
    let root_canon = canon_clean(root_dir).unwrap_or_else(|| root_dir.to_path_buf());
    let root_key = workspace_cache_key(&root_canon);
    let ws_lock = workspace_update_lock(&root_key);
    let _ws_guard = ws_lock.lock().unwrap_or_else(|e| e.into_inner());

    let existing: HashMap<String, Arc<IndexedFile>> = {
        let mut guard = INDEX_CACHE.lock().unwrap();
        let (_, cache) = guard.get_or_insert_with(|| (0, HashMap::new()));
        cache
            .get(&root_key)
            .filter(|ws| ws.registry_gen == reg.generation)
            .map(|ws| ws.files.clone())
            .unwrap_or_default()
    };
    on_after_snapshot();

    let Some(root_handle) = DirHandle::open_root(&root_canon) else {
        return IndexedWorkspace {
            files: crate::fsapi::file_list(&root_canon).as_ref().clone(),
            lookup: Arc::default(),
        };
    };
    let file_list = crate::fsapi::file_list(&root_canon);
    let started = Instant::now();
    let mut live_set = HashSet::with_capacity(file_list.len());
    let mut updated: Vec<(String, Arc<IndexedFile>)> = Vec::new();

    for rel in file_list.iter() {
        if !is_safe_rel(rel) || is_ignored_asset(rel) {
            continue;
        }
        let lang = reg.lang_for_path(rel);
        if LangRegistry::is_other(&lang) {
            continue;
        }
        let Some((file, meta)) = root_handle.open_contained(&root_canon, rel) else {
            continue;
        };
        if started.elapsed() > std::time::Duration::from_secs(6) {
            if existing.contains_key(rel) {
                live_set.insert(rel.clone());
            }
            continue;
        }
        live_set.insert(rel.clone());
        let mt = mtime_ms(&meta);
        let sz = meta.len();
        if existing
            .get(rel)
            .is_some_and(|prev| prev.mtime == mt && prev.size == sz && prev.lang == lang)
        {
            continue;
        }
        let Some(text) = read_text_from_file(file) else {
            continue;
        };
        let defs = extract_definitions(reg, &lang, &text);
        updated.push((
            rel.clone(),
            Arc::new(IndexedFile {
                mtime: mt,
                size: sz,
                lang,
                defs,
            }),
        ));
    }

    let mut guard = INDEX_CACHE.lock().unwrap();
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
    let gen_changed = ws.registry_gen != reg.generation;
    if gen_changed {
        ws.files.clear();
        ws.registry_gen = reg.generation;
    }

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

    let before_len = ws.files.len();
    ws.files.retain(|k, _| live_set.contains(k));
    if ws.files.len() != before_len {
        changed = true;
    }

    if changed || was_evicted || (ws.lookup.by_name.is_empty() && !ws.files.is_empty()) {
        ws.rebuild_lookup();
    }

    IndexedWorkspace {
        files: file_list.as_ref().clone(),
        lookup: ws.lookup.clone(),
    }
}

// ---------- Definition resolution ----------

fn record_module_import_targets<F, R>(
    reg: &LangRegistry,
    root_dir: &Path,
    targets: Vec<ModuleImportTarget>,
    symbol: &str,
    read_target: &R,
    record_loc: &mut F,
) where
    F: FnMut(NavLocation),
    R: Fn(&str) -> Option<String>,
{
    for mt in targets {
        if let Some(ref orig_sym) = mt.target_sym {
            if let Some(t) = read_target(&mt.target_rel) {
                let target_lang = reg.lang_for_path(&mt.target_rel);
                let mut matched = false;
                for def in extract_definitions(reg, &target_lang, &t)
                    .into_iter()
                    .filter(|d| d.name == *orig_sym)
                {
                    matched = true;
                    record_loc(NavLocation {
                        abs_path: join_abs(root_dir, &mt.target_rel),
                        path: mt.target_rel.clone(),
                        line: def.line,
                        col: def.col,
                        len: def.len,
                        end_line: None,
                        kind: def.kind.into(),
                        symbol: def.name,
                        container: def.container,
                        preview: def.preview,
                        score: 1550,
                        source: "import".into(),
                    });
                }
                if matched {
                    continue;
                }
            }
        } else {
            let abs = join_abs(root_dir, &mt.target_rel);
            let preview = read_target(&mt.target_rel)
                .and_then(|t| {
                    line_spans(&t)
                        .first()
                        .map(|l| trunc_chars(l, MAX_PREVIEW_CHARS))
                })
                .unwrap_or_else(|| mt.target_rel.clone());
            record_loc(NavLocation {
                path: mt.target_rel,
                abs_path: abs,
                line: 1,
                col: 0,
                len: 0,
                end_line: None,
                kind: "file".into(),
                symbol: symbol.to_string(),
                container: None,
                preview,
                score: 1480,
                source: "import".into(),
            });
        }
    }
}

fn resolve_definition(provider: &str, req: &DefRequest) -> Result<NavDefinitionResult> {
    let reg = active_registry();
    resolve_definition_with_reg(&reg, provider, req)
}

pub(crate) fn resolve_definition_with_reg(
    reg: &LangRegistry,
    provider: &str,
    req: &DefRequest,
) -> Result<NavDefinitionResult> {
    let raw_root = crate::paths::expand(&req.root);
    let root_dir = expand_root(&req.root)?;
    let IndexedWorkspace {
        files: all_files,
        lookup: index,
    } = update_workspace_index_with_reg(reg, &root_dir, || {});
    let cur_rel = normalize_rel_path(&root_dir, Some(&raw_root), &req.path);
    let req_kind = req.kind.as_deref().unwrap_or("auto");

    let read_target = |rel: &str| -> Option<String> {
        if let Some(ref draft) = req.content {
            if !cur_rel.is_empty() && norm_cmp(rel) == norm_cmp(&cur_rel) {
                return Some(draft.clone());
            }
        }
        read_contained_text_file(&root_dir, &root_dir.join(rel))
    };

    if req_kind == "path"
        || (req_kind == "auto"
            && req
                .path_text
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()))
    {
        let raw_path = req
            .path_text
            .as_deref()
            .or(req.symbol.as_deref())
            .unwrap_or("")
            .trim();
        let (clean, target_line, target_col) = parse_path_and_line(raw_path);
        let mut locations = Vec::new();
        if let Some(rel) = resolve_import_specifier(reg, &root_dir, &cur_rel, &clean, &all_files) {
            let abs = join_abs(&root_dir, &rel);
            let preview = read_target(&rel)
                .and_then(|t| {
                    line_spans(&t)
                        .get(target_line.saturating_sub(1))
                        .map(|l| trunc_chars(l, MAX_PREVIEW_CHARS))
                })
                .unwrap_or_else(|| rel.clone());
            locations.push(NavLocation {
                path: rel,
                abs_path: abs,
                line: target_line,
                col: target_col,
                len: 0,
                end_line: None,
                kind: "file".into(),
                symbol: clean.clone(),
                container: None,
                preview,
                score: 1000,
                source: "path".into(),
            });
        }
        return Ok(NavDefinitionResult {
            provider: provider.into(),
            kind: "path".into(),
            query: raw_path.to_string(),
            at_definition: false,
            locations,
        });
    }

    let symbol = req.symbol.as_deref().unwrap_or("").trim();
    if symbol.is_empty() {
        return Ok(NavDefinitionResult {
            provider: provider.into(),
            kind: "symbol".into(),
            query: String::new(),
            at_definition: false,
            locations: Vec::new(),
        });
    }

    let cur_lang = reg.lang_for_path(&cur_rel);
    let has_draft_content = req.content.is_some();
    let cur_text = req
        .content
        .clone()
        .or_else(|| {
            (!cur_rel.is_empty())
                .then(|| read_contained_text_file(&root_dir, &root_dir.join(&cur_rel)))
                .flatten()
        })
        .unwrap_or_default();

    let cur_lines = line_spans(&cur_text);
    let cur_line_text = cur_lines.get(req.line.saturating_sub(1)).copied().unwrap_or("");
    let on_import_line = is_import_line(reg, &cur_lang, cur_line_text.trim());
    let cur_defs = if !cur_text.is_empty() {
        extract_definitions(reg, &cur_lang, &cur_text)
    } else {
        Vec::new()
    };
    let local_defs = if !cur_text.is_empty() && !on_import_line {
        resolve_visible_local_bindings(reg, &cur_lang, &cur_text, symbol, req.line, req.col)
    } else {
        Vec::new()
    };

    let overlaps_cursor = |d: &IndexedDef| {
        d.name == symbol && d.line == req.line && req.col >= d.col && req.col <= d.col + d.len
    };
    let at_definition = !on_import_line
        && (cur_defs.iter().any(overlaps_cursor)
            || local_defs.iter().any(|(_, d)| overlaps_cursor(d)));
    let shadowed_by_local =
        !on_import_line && req.container.is_none() && local_defs.iter().any(|(sd, _)| *sd > 0);

    let effective_container: Option<String> = match req.container.as_deref() {
        Some("this" | "self" | "Self") if !cur_text.is_empty() => {
            find_enclosing_container(reg, &cur_lang, &cur_text, req.line)
        }
        Some(c) if !c.is_empty() => Some(c.to_string()),
        _ => None,
    };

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

    // 0. Inner-scope lexical binding shadows imports and workspace symbols.
    if shadowed_by_local {
        for (sd, def) in &local_defs {
            if at_definition && overlaps_cursor(def) {
                continue;
            }
            if *sd > 0 {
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
                    score: 1650,
                    source: "local".into(),
                });
                break;
            }
        }
    }

    // 1. Import-tracked target in current file (when not lexically shadowed by a local declaration)
    if !cur_text.is_empty() && !shadowed_by_local {
        match cur_lang.as_ref() {
            LANG_JSTS => {
                for imp in find_js_import_for_symbol(&cur_text, symbol, req.container.as_deref()) {
                    if let Some(target_rel) =
                        resolve_import_specifier(reg, &root_dir, &cur_rel, &imp.spec, &all_files)
                    {
                        if let Some((final_rel, def)) = resolve_js_reexport_chain(
                            reg,
                            &root_dir,
                            &target_rel,
                            &imp.imported_name,
                            &cur_rel,
                            req.content.as_deref(),
                            &all_files,
                            2,
                        ) {
                            record_loc(NavLocation {
                                abs_path: join_abs(&root_dir, &final_rel),
                                path: final_rel,
                                line: def.line,
                                col: def.col,
                                len: def.len,
                                end_line: None,
                                kind: def.kind.into(),
                                symbol: def.name,
                                container: def.container,
                                preview: def.preview,
                                score: 1550,
                                source: "import".into(),
                            });
                        } else if imp.is_star || imp.is_default || imp.imported_name == symbol {
                            let abs = join_abs(&root_dir, &target_rel);
                            let preview = read_target(&target_rel)
                                .and_then(|t| {
                                    line_spans(&t)
                                        .first()
                                        .map(|l| trunc_chars(l, MAX_PREVIEW_CHARS))
                                })
                                .unwrap_or_else(|| target_rel.clone());
                            record_loc(NavLocation {
                                path: target_rel,
                                abs_path: abs,
                                line: 1,
                                col: 0,
                                len: 0,
                                end_line: None,
                                kind: "file".into(),
                                symbol: symbol.to_string(),
                                container: None,
                                preview,
                                score: 1480,
                                source: "import".into(),
                            });
                        }
                    }
                }
            }
            LANG_RUST => {
                for (target_rel, orig_sym) in find_rust_use_targets(
                    &root_dir,
                    &cur_rel,
                    &cur_text,
                    symbol,
                    req.container.as_deref(),
                ) {
                    if let Some(t) = read_target(&target_rel) {
                        for def in extract_definitions(reg, LANG_RUST, &t)
                            .into_iter()
                            .filter(|d| d.name == orig_sym)
                        {
                            record_loc(NavLocation {
                                abs_path: join_abs(&root_dir, &target_rel),
                                path: target_rel.clone(),
                                line: def.line,
                                col: def.col,
                                len: def.len,
                                end_line: None,
                                kind: def.kind.into(),
                                symbol: def.name,
                                container: def.container,
                                preview: def.preview,
                                score: 1550,
                                source: "import".into(),
                            });
                        }
                    }
                }
            }
            LANG_PYTHON => {
                for (target_rel, orig_sym) in
                    find_py_import_targets(reg, &root_dir, &cur_rel, &cur_text, symbol, &all_files)
                {
                    if let Some(t) = read_target(&target_rel) {
                        for def in extract_definitions(reg, LANG_PYTHON, &t)
                            .into_iter()
                            .filter(|d| d.name == orig_sym)
                        {
                            record_loc(NavLocation {
                                abs_path: join_abs(&root_dir, &target_rel),
                                path: target_rel.clone(),
                                line: def.line,
                                col: def.col,
                                len: def.len,
                                end_line: None,
                                kind: def.kind.into(),
                                symbol: def.name,
                                container: def.container,
                                preview: def.preview,
                                score: 1550,
                                source: "import".into(),
                            });
                        }
                    }
                }
            }
            LANG_LUA => {
                let targets = find_lua_import_targets(
                    reg,
                    &root_dir,
                    &cur_rel,
                    &cur_text,
                    symbol,
                    req.container.as_deref(),
                    &all_files,
                );
                record_module_import_targets(
                    reg,
                    &root_dir,
                    targets,
                    symbol,
                    &read_target,
                    &mut record_loc,
                );
            }
            _ => {}
        }
        // Declarative `importPatterns` from `languages.json` or `~/.yi-console/code-nav-langs.json`
        if let Some(spec) = reg.spec(&cur_lang) {
            if !spec.import_patterns.is_empty() {
                let targets = find_declarative_import_targets(
                    reg,
                    spec,
                    &root_dir,
                    &cur_rel,
                    &cur_text,
                    symbol,
                    req.container.as_deref(),
                    &all_files,
                );
                record_module_import_targets(
                    reg,
                    &root_dir,
                    targets,
                    symbol,
                    &read_target,
                    &mut record_loc,
                );
            }
        }
    }

    // 2. Same-file definitions & top-level local declarations
    if !cur_text.is_empty() && !shadowed_by_local {
        for def in cur_defs.iter().filter(|d| d.name == symbol) {
            if at_definition && overlaps_cursor(def) {
                continue;
            }
            let same_file_score = match (effective_container.as_deref(), def.container.as_deref()) {
                (Some(ec), Some(dc)) if dc == ec => 1460,
                (Some(ec), Some(dc)) if dc.eq_ignore_ascii_case(ec) => 1440,
                (Some(_), Some(_)) => 1300,
                _ => 1400,
            };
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
                score: same_file_score,
                source: "same-file".into(),
            });
        }
        if !on_import_line {
            for (_, def) in local_defs {
                if at_definition && overlaps_cursor(&def) {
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
                    symbol: def.name,
                    container: def.container,
                    preview: def.preview,
                    score: 1380,
                    source: "same-file".into(),
                });
            }
        }
    }

    // 3. Workspace index matches (skipping the active unsaved buffer's stale disk entry & shadowed imports)
    if !shadowed_by_local {
        let caller_is_test = is_test_path(&cur_rel);
        for (rel, lang, def) in index.query(symbol) {
            if has_draft_content && !cur_rel.is_empty() && norm_cmp(&rel) == norm_cmp(&cur_rel) {
                continue;
            }
            if at_definition && norm_cmp(&rel) == norm_cmp(&cur_rel) && overlaps_cursor(&def) {
                continue;
            }
            let same_lang = LangRegistry::is_other(&cur_lang) || lang == cur_lang;
            let score = score_indexed_def(
                &rel,
                &cur_rel,
                same_lang,
                caller_is_test,
                effective_container.as_deref(),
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
                source: "index".into(),
            });
        }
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
        provider: provider.into(),
        kind: "symbol".into(),
        query: symbol.to_string(),
        at_definition,
        locations,
    })
}

// ---------- Reference lookup ----------

fn ext_lower(rel: &str) -> Option<String> {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    base.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty())
}

pub(crate) fn find_references(provider: &str, req: &RefRequest) -> Result<NavReferencesResult> {
    let raw_root = crate::paths::expand(&req.root);
    let root_dir = expand_root(&req.root)?;
    let symbol = req.symbol.trim();
    if symbol.is_empty() {
        return Ok(NavReferencesResult {
            provider: provider.into(),
            symbol: String::new(),
            truncated: false,
            total_files: 0,
            total_hits: 0,
            hits: Vec::new(),
        });
    }

    let reg = active_registry();
    let cur_rel = normalize_rel_path(&root_dir, Some(&raw_root), &req.path);
    let target_lang = reg.lang_for_path(&cur_rel);
    let target_is_code = reg.is_code(&target_lang);
    let target_is_other = LangRegistry::is_other(&target_lang);
    let target_ext = ext_lower(&cur_rel);
    let files = crate::fsapi::file_list(&root_dir);
    let lang_match = |rel: &str, allow_any: bool| -> bool {
        if allow_any {
            return true;
        }
        let fl = reg.lang_for_path(rel);
        if target_is_code {
            fl == target_lang
        } else if target_lang.as_ref() == LANG_CSS {
            fl.as_ref() == LANG_CSS
                || fl.as_ref() == LANG_JSTS
                || rel.ends_with(".html")
                || rel.ends_with(".htm")
        } else if target_is_other {
            target_ext
                .as_deref()
                .is_none_or(|ext| ext_lower(rel).as_deref() == Some(ext))
        } else {
            true
        }
    };

    let mut result = scan_references(&reg, provider, &root_dir, &cur_rel, symbol, req, &files, |r| {
        lang_match(r, false)
    });
    if result.hits.is_empty() && (target_is_code || target_is_other) {
        result = scan_references(&reg, provider, &root_dir, &cur_rel, symbol, req, &files, |r| {
            lang_match(r, true)
        });
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn scan_references<F: Fn(&str) -> bool>(
    reg: &LangRegistry,
    provider: &str,
    root_dir: &Path,
    cur_rel: &str,
    symbol: &str,
    req: &RefRequest,
    files: &[String],
    filter: F,
) -> NavReferencesResult {
    let mut candidates: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|rel| is_safe_rel(rel) && !is_ignored_asset(rel) && filter(rel))
        .collect();
    if req.content.is_some()
        && !cur_rel.is_empty()
        && is_safe_rel(cur_rel)
        && !is_ignored_asset(cur_rel)
        && filter(cur_rel)
        && !candidates.iter().any(|r| norm_cmp(r) == norm_cmp(cur_rel))
    {
        candidates.push(cur_rel);
    }
    candidates.sort_by(|a, b| {
        let a_cur = norm_cmp(a) == norm_cmp(cur_rel);
        let b_cur = norm_cmp(b) == norm_cmp(cur_rel);
        b_cur
            .cmp(&a_cur)
            .then_with(|| shared_dir_depth(b, cur_rel).cmp(&shared_dir_depth(a, cur_rel)))
            .then_with(|| a.cmp(b))
    });

    let started = Instant::now();
    let budget = std::time::Duration::from_secs(8);
    let mut hits = Vec::new();
    let mut hit_files = HashSet::new();
    let mut truncated = false;
    let sym_utf16 = utf16_len(symbol);
    let step_utf8 = symbol.chars().next().map_or(1, char::len_utf8);
    let mut checks = 0usize;

    let root_clean = canon_clean(root_dir).unwrap_or_else(|| root_dir.to_path_buf());
    let root_handle = DirHandle::open_root(&root_clean);

    'files: for rel in candidates {
        if started.elapsed() > budget {
            truncated = true;
            break;
        }
        let is_cur = !cur_rel.is_empty() && norm_cmp(rel) == norm_cmp(cur_rel);
        let text: String = if is_cur {
            if let Some(ref draft) = req.content {
                draft.clone()
            } else {
                let Some(ref dh) = root_handle else {
                    continue;
                };
                let Some(t) =
                    read_contained_text_file_with(&root_clean, dh, &root_clean.join(rel))
                else {
                    continue;
                };
                t
            }
        } else {
            let Some(ref dh) = root_handle else {
                continue;
            };
            let Some(t) = read_contained_text_file_with(&root_clean, dh, &root_clean.join(rel))
            else {
                continue;
            };
            t
        };
        if !text.contains(symbol) {
            continue;
        }

        let lang = reg.lang_for_path(rel);
        let mut def_spans: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
        let file_defs = if LangRegistry::is_other(&lang) && is_cur && CtagsFallbackProvider::is_available() {
            CtagsFallbackProvider::definitions_for_file(
                &root_clean,
                rel,
                req.content.as_deref(),
            )
        } else {
            extract_definitions(reg, &lang, &text)
        };
        for d in file_defs {
            if d.name == symbol {
                def_spans
                    .entry(d.line)
                    .or_default()
                    .push((d.col, d.col + d.len));
            }
        }
        if is_cur {
            for (_, d) in
                resolve_visible_local_bindings(reg, &lang, &text, symbol, req.line, req.col)
            {
                def_spans
                    .entry(d.line)
                    .or_default()
                    .push((d.col, d.col + d.len));
            }
        }

        let lines = line_spans(&text);
        let mut abs_cached: Option<String> = None;

        for (i, line) in lines.iter().enumerate() {
            let ln = i + 1;
            let line_is_import = is_import_line(reg, &lang, line.trim());
            let line_def_spans = def_spans.get(&ln);
            let mut from = 0usize;
            let mut cursor_byte = 0usize;
            let mut cursor_utf16 = 0usize;
            let mut line_ctx: Option<(String, Vec<String>)> = None;

            while let Some(pos) = line[from..].find(symbol) {
                checks += 1;
                if checks & 63 == 0 && started.elapsed() > budget {
                    truncated = true;
                    break 'files;
                }
                let start = from + pos;
                let end = start + symbol.len();
                let before_ok = !line[..start].chars().next_back().is_some_and(is_word_char);
                let after_ok = !line[end..].chars().next().is_some_and(is_word_char);
                if !(before_ok && after_ok) {
                    from = start + step_utf8;
                    continue;
                }
                from = end;
                cursor_utf16 += utf16_len(&line[cursor_byte..start]);
                cursor_byte = start;
                let col = cursor_utf16;
                let hit_end = col + sym_utf16;
                let is_decl_hit = !line_is_import
                    && line_def_spans
                        .is_some_and(|spans| spans.iter().any(|&(s, e)| col == s && hit_end == e));
                if !req.include_declaration && is_cur && ln == req.line && is_decl_hit {
                    continue;
                }
                let (text_line, context) = line_ctx.get_or_insert_with(|| {
                    let ctx_start = ln.saturating_sub(req.context_lines).max(1);
                    let ctx_end = (ln + req.context_lines).min(lines.len());
                    let ctx: Vec<String> = lines[ctx_start - 1..ctx_end]
                        .iter()
                        .map(|l| trunc_line(l, MAX_CONTEXT_CHARS))
                        .collect();
                    (trunc_line(line, MAX_CONTEXT_CHARS), ctx)
                });
                let abs = abs_cached
                    .get_or_insert_with(|| join_abs(root_dir, rel))
                    .clone();
                let ctx_start = ln.saturating_sub(req.context_lines).max(1);
                hits.push(NavReferenceHit {
                    path: rel.to_string(),
                    abs_path: abs,
                    line: ln,
                    col,
                    len: sym_utf16,
                    text: text_line.clone(),
                    is_definition: is_decl_hit,
                    context_start_line: ctx_start,
                    context: context.clone(),
                });
                hit_files.insert(rel.to_string());
                if hits.len() >= req.limit {
                    truncated = true;
                    break 'files;
                }
            }
        }
    }

    NavReferencesResult {
        provider: provider.into(),
        symbol: symbol.to_string(),
        truncated,
        total_files: hit_files.len(),
        total_hits: hits.len(),
        hits,
    }
}
