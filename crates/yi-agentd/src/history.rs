//! Generic local & ACP session history discovery, incremental SQLite indexing, caching,
//! Git project/worktree resolution, and single-flight ACP `session/list` helpers.
//!
//! All agent-specific file layouts, parsers, and subagent disk log readers live vertically
//! inside `crates/yi-agentd/src/agents/<name>/history.rs`.

use crate::store::{CachedHistoryRow, Store};
use crate::util::{now_ms, parse_iso, truncate};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use yi_proto::*;

pub(crate) const SMALL_FILE_THRESHOLD: u64 = 256 * 1024;
pub(crate) const HEAD_SCAN_BUDGET: u64 = 512 * 1024;
pub(crate) const HEAD_FALLBACK_BUDGET: u64 = 2 * 1024 * 1024;
pub(crate) const TAIL_SCAN_WINDOWS: &[u64] = &[64 * 1024, 256 * 1024, 1024 * 1024];
pub(crate) const ACP_CACHE_TTL_MS: i64 = 60_000;
const GIT_META_CACHE_TTL: Duration = Duration::from_secs(60);

type AcpWaitResult = std::result::Result<Vec<HistoryEntry>, String>;
type AcpInflightRx = tokio::sync::watch::Receiver<Option<AcpWaitResult>>;

struct AcpInflightGuard {
    key: (String, String),
}

impl Drop for AcpInflightGuard {
    fn drop(&mut self) {
        if let Some(map) = ACP_INFLIGHT.get() {
            map.lock().unwrap().remove(&self.key);
        }
    }
}

static PATH_CACHE: Mutex<Option<HashMap<(String, String), PathBuf>>> = Mutex::new(None);
static GIT_META_CACHE: Mutex<Option<HashMap<String, (Instant, Option<String>, Option<String>)>>> = Mutex::new(None);
static ACP_INFLIGHT: OnceLock<Mutex<HashMap<(String, String), AcpInflightRx>>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
pub struct HistoryListOpts {
    pub agent: Option<AgentId>,
    pub cwd: Option<String>,
    pub since_ms: Option<i64>,
    pub limit: Option<usize>,
    pub include_noise: bool,
    pub refresh: bool,
    pub cached_first: bool,
    pub local_only: bool,
}

/// Shared execution context passed into each agent's `AgentHistory::list_history`.
pub struct HistoryListContext<'a> {
    pub opts: &'a HistoryListOpts,
    pub store: Option<&'a Store>,
    pub settings: &'a DaemonSettings,
    pub accounts: Option<&'a crate::accounts::AccountManager>,
}

/// Entries and cache/sync metadata contributed by one `AgentHistory::list_history` call.
#[derive(Debug, Default)]
pub struct HistoryListContribution {
    pub entries: Vec<(HistoryEntry, Option<PathBuf>)>,
    pub from_cache: bool,
    pub syncing: bool,
}

/// A tool session that a terminal-mode process may have created, for `Hub::guess_terminal_session`.
#[derive(Debug, Clone)]
pub struct TermCandidate {
    pub id: String,
    pub cwd: String,
    pub started: i64,
    pub pid: Option<u32>,
    pub updated: i64,
}

/// Parsed structured activity from an agent's on-disk subagent transcript.
#[derive(Debug, Clone, Default)]
pub struct SubagentDiskLog {
    pub events: Vec<Event>,
    pub prompt: Option<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub tool_uses: u64,
    pub total_tokens: Option<u64>,
    pub activity: Option<String>,
    pub activity_detail: Option<String>,
    pub truncated: bool,
    pub source: Option<String>,
}

/// Shared helper for file-backed agents that scan local logs via SQLite incremental index.
pub(crate) async fn list_indexed_files<F>(
    agent_key: &'static str,
    ctx: &HistoryListContext<'_>,
    scan: F,
) -> HistoryListContribution
where
    F: FnOnce(
            HashMap<String, CachedHistoryRow>,
            Option<i64>,
        ) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool)
        + Send
        + 'static,
{
    let index = ctx
        .store
        .and_then(|s| s.load_history_index(agent_key).ok())
        .unwrap_or_default();
    let since = ctx.opts.since_ms;
    let (entries, upserts, stale, hit_cache) =
        tokio::task::spawn_blocking(move || scan(index, since))
            .await
            .unwrap_or_default();
    if let Some(s) = ctx.store {
        let _ = s.upsert_history_index_batch(agent_key, &upserts, &stale);
    }
    HistoryListContribution {
        entries: entries.into_iter().map(|(e, p)| (e, Some(p))).collect(),
        from_cache: hit_cache,
        syncing: false,
    }
}

#[derive(Debug, Clone)]
struct LocalFileRecord {
    path: PathBuf,
    mtime_ms: i64,
    size: u64,
}

#[derive(Debug, Clone)]
struct ScannedFile {
    path: String,
    mtime_ms: i64,
    size: u64,
    entry: Option<HistoryEntry>,
}

pub(crate) fn file_meta_pair(p: &Path) -> Option<(i64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some((mtime, m.len()))
}

pub(crate) fn mtime_ms(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

pub(crate) fn remember_path(agent_id: &str, id: &str, p: &Path) {
    if agent_id.is_empty() || id.is_empty() {
        return;
    }
    PATH_CACHE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert((agent_id.to_string(), id.to_string()), p.to_path_buf());
}

pub(crate) fn lookup_cached_path(agent_id: &str, id: &str) -> Option<PathBuf> {
    let p = PATH_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&(agent_id.to_string(), id.to_string())).cloned())?;
    p.is_file().then_some(p)
}

/// List history entries using the supplied `AgentRegistry` (used by `hub/terminal.rs`).
pub async fn list_with_registry(
    agent: Option<AgentId>,
    registry: &crate::agents::AgentRegistry,
    settings: &DaemonSettings,
    accounts: Option<&crate::accounts::AccountManager>,
) -> Vec<HistoryEntry> {
    let opts = HistoryListOpts {
        agent,
        include_noise: true,
        refresh: true,
        cached_first: false,
        ..Default::default()
    };
    let imported = HashMap::new();
    list_query_with_registry(opts, None, registry, settings, accounts, &imported)
        .await
        .entries
}

/// Full 3-tier history query driven by registered `AgentHistory` implementations.
pub async fn list_query_with_registry(
    opts: HistoryListOpts,
    store: Option<&Store>,
    registry: &crate::agents::AgentRegistry,
    settings: &DaemonSettings,
    accounts: Option<&crate::accounts::AccountManager>,
    imported_map: &HashMap<(String, String), String>,
) -> HistoryListResponse {
    let t0 = Instant::now();
    let ctx = HistoryListContext {
        opts: &opts,
        store,
        settings,
        accounts,
    };
    let mut raw: Vec<(HistoryEntry, Option<PathBuf>)> = vec![];
    let mut from_cache = false;
    let mut syncing = false;

    let candidates: Vec<std::sync::Arc<dyn crate::agents::AiAgent>> = if let Some(ref aid) = opts.agent {
        registry.resolve(aid, settings).into_iter().collect()
    } else {
        registry.builtins().to_vec()
    };

    for agent in candidates {
        let Some(hist) = agent.history() else {
            continue;
        };
        let contrib = hist.list_history(&ctx).await;
        from_cache |= contrib.from_cache;
        syncing |= contrib.syncing;
        raw.extend(contrib.entries);
    }

    // Deduplicate same (agent, id) entries if multiple roots/sources surfaced the same id,
    // carrying along the winning source path so PATH_CACHE points to the selected copy.
    let deduped = deduplicate_history_entries(raw);

    for (entry, path) in &deduped {
        if let Some(p) = path {
            let agent_key = entry
                .agent
                .as_ref()
                .map(AgentId::as_str)
                .unwrap_or_else(|| entry.tool.as_str());
            remember_path(agent_key, &entry.id, p);
        }
    }

    // Enrich project_root, branch, imported_session_id, noise flag; apply since_ms, cwd & noise filters.
    let filter_cwd = opts.cwd.as_deref().map(norm_dir).filter(|s| !s.is_empty());
    let mut noise_count = 0usize;
    let mut filtered = Vec::with_capacity(deduped.len());

    for (mut e, _) in deduped {
        if let Some(since) = opts.since_ms {
            if e.updated_at < since {
                continue;
            }
        }
        if !e.cwd.is_empty() {
            let (root, branch) = resolve_project_info(&e.cwd);
            e.project_root = root;
            e.branch = branch;
        }
        let entry_agent_key = e
            .agent
            .as_ref()
            .map(|a| a.as_str().to_string())
            .unwrap_or_else(|| e.tool.as_str().to_string());
        if let Some(sid) = imported_map.get(&(entry_agent_key, e.id.clone())) {
            e.imported_session_id = Some(sid.clone());
        }
        if let Some(ref fc) = filter_cwd {
            let cwd_match = !e.cwd.is_empty() && under_dir(&norm_dir(&e.cwd), fc);
            let root_match = e
                .project_root
                .as_deref()
                .is_some_and(|r| under_dir(&norm_dir(r), fc));
            if !cwd_match && !root_match {
                continue;
            }
        }
        let noisy = is_noise_entry(&e);
        e.noise = noisy;
        if noisy {
            noise_count += 1;
            if !opts.include_noise {
                continue;
            }
        }
        filtered.push(e);
    }

    filtered.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let mut truncated = false;
    if let Some(limit) = opts.limit {
        if filtered.len() > limit {
            filtered.truncate(limit);
            truncated = true;
        }
    }

    HistoryListResponse {
        entries: filtered,
        noise_count,
        from_cache,
        syncing,
        truncated,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    }
}

/// Deduplicate same `(agent, id)` entries across roots/accounts, keeping the newest entry and source path.
fn deduplicate_history_entries(
    raw: Vec<(HistoryEntry, Option<PathBuf>)>,
) -> Vec<(HistoryEntry, Option<PathBuf>)> {
    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    let mut deduped: Vec<(HistoryEntry, Option<PathBuf>)> = Vec::with_capacity(raw.len());
    for (entry, path) in raw {
        let key = (
            entry
                .agent
                .as_ref()
                .map(|a| a.as_str().to_string())
                .unwrap_or_else(|| entry.tool.as_str().to_string()),
            entry.id.clone(),
        );
        if let Some(&idx) = seen.get(&key) {
            let (existing, existing_path) = &mut deduped[idx];
            if entry.updated_at > existing.updated_at {
                let fallback_title = existing.title.clone();
                let fallback_cwd = existing.cwd.clone();
                *existing = entry;
                if path.is_some() {
                    *existing_path = path;
                }
                if existing.title.is_empty() {
                    existing.title = fallback_title;
                }
                if existing.cwd.is_empty() {
                    existing.cwd = fallback_cwd;
                }
            } else if existing_path.is_none() && path.is_some() {
                *existing_path = path;
            }
        } else {
            seen.insert(key, deduped.len());
            deduped.push((entry, path));
        }
    }
    deduped
}

pub(crate) fn session_not_found(tool: &str, id: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "history.sessionNotFound",
        format!("{tool} session not found: {id}"),
    )
    .param("tool", tool)
    .param("id", id)
    .into()
}

// ---------------- Path normalization, Git project resolution, noise filter ----------------

pub(crate) fn norm_dir(p: &str) -> String {
    let mut s = p.trim().trim_start_matches(r"\\?\").to_string();
    let home = crate::paths::home().to_string_lossy().to_string();
    if s == "~" || s.starts_with("~/") || s.starts_with("~\\") {
        s = format!("{}{}", home, &s[1..]);
    }
    s = s.replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        s = s.to_lowercase();
    }
    s
}

fn under_dir(p: &str, dir: &str) -> bool {
    p == dir || (dir == "/" && p.starts_with('/')) || p.starts_with(&format!("{dir}/"))
}

fn is_noise_entry(e: &HistoryEntry) -> bool {
    let cwd = e.cwd.trim();
    if cwd.is_empty() {
        return true;
    }
    let nc = norm_dir(cwd);
    let base = norm_dir(&crate::paths::base_dir().to_string_lossy());
    if under_dir(&nc, &format!("{base}/probe")) || under_dir(&nc, &format!("{base}/accounts")) {
        return true;
    }
    if under_dir(&nc, "/tmp")
        || under_dir(&nc, "/private/tmp")
        || under_dir(&nc, "/var/folders")
        || under_dir(&nc, "/private/var/folders")
    {
        return true;
    }
    let tmp_raw = std::env::temp_dir();
    let sys_tmp = norm_dir(&tmp_raw.to_string_lossy());
    if !sys_tmp.is_empty() && under_dir(&nc, &sys_tmp) {
        return true;
    }
    if let Ok(canon_tmp) = std::fs::canonicalize(&tmp_raw) {
        let sys_tmp_c = norm_dir(&canon_tmp.to_string_lossy());
        if !sys_tmp_c.is_empty() && under_dir(&nc, &sys_tmp_c) {
            return true;
        }
    }
    if e.message_count == Some(0) {
        return true;
    }
    false
}

fn read_head_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(r) = trimmed.strip_prefix("ref: ") {
        Some(
            r.strip_prefix("refs/heads/")
                .unwrap_or(r)
                .to_string(),
        )
    } else if !trimmed.is_empty() {
        Some(trimmed.chars().take(7).collect())
    } else {
        None
    }
}

/// Detect the enclosing git repository root (merging linked worktrees back to their main repo)
/// and branch without spawning any `git` subprocess.
pub(crate) fn resolve_project_info(cwd: &str) -> (Option<String>, Option<String>) {
    let key = norm_dir(cwd);
    if key.is_empty() {
        return (None, None);
    }
    {
        let mut cache = GIT_META_CACHE.lock().unwrap();
        let map = cache.get_or_insert_with(HashMap::new);
        if let Some((ts, root, branch)) = map.get(&key) {
            if ts.elapsed() < GIT_META_CACHE_TTL {
                return (root.clone(), branch.clone());
            }
        }
    }
    let result = resolve_project_info_uncached(cwd);
    let mut cache = GIT_META_CACHE.lock().unwrap();
    let map = cache.get_or_insert_with(HashMap::new);
    if map.len() > 2048 {
        map.clear();
    }
    map.insert(key, (Instant::now(), result.0.clone(), result.1.clone()));
    result
}

fn resolve_project_info_uncached(cwd: &str) -> (Option<String>, Option<String>) {
    let start = crate::paths::expand(cwd);
    if !start.exists() {
        return (None, None);
    }
    let mut cur = if start.is_file() {
        start.parent().map(Path::to_path_buf).unwrap_or(start)
    } else {
        start
    };
    for _ in 0..8 {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            let branch = read_head_branch(&dot_git);
            let canon = dot_git
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .unwrap_or_else(|| cur.clone());
            let clean = canon
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();
            return (Some(clean), branch);
        }
        if dot_git.is_file() {
            if let Ok(content) = std::fs::read_to_string(&dot_git) {
                if let Some(raw_gitdir) = content.lines().find_map(|l| l.strip_prefix("gitdir:")) {
                    let gd_str = raw_gitdir.trim();
                    let gd_path = if Path::new(gd_str).is_absolute() {
                        PathBuf::from(gd_str)
                    } else {
                        cur.join(gd_str)
                    };
                    let branch = read_head_branch(&gd_path);
                    let common_dir = std::fs::read_to_string(gd_path.join("commondir"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(|rel| {
                            let p = PathBuf::from(&rel);
                            if p.is_absolute() {
                                p
                            } else {
                                gd_path.join(p)
                            }
                        })
                        .and_then(|p| p.canonicalize().ok());
                    let main_root = common_dir
                        .as_deref()
                        .and_then(|p| p.parent())
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| cur.clone());
                    let clean = main_root
                        .to_string_lossy()
                        .trim_start_matches(r"\\?\")
                        .to_string();
                    return (Some(clean), branch);
                }
            }
            return (None, None);
        }
        if !cur.pop() {
            break;
        }
    }
    (None, None)
}

// ---------------- Generic file scanning & subagent log helpers ----------------

fn collect_records(files: Vec<PathBuf>) -> Vec<LocalFileRecord> {
    let mut recs: Vec<LocalFileRecord> = files
        .into_iter()
        .filter_map(|path| {
            let (mtime_ms, size) = file_meta_pair(&path)?;
            Some(LocalFileRecord { path, mtime_ms, size })
        })
        .collect();
    recs.sort_by(|a, b| b.mtime_ms.cmp(&a.mtime_ms));
    recs
}

pub(crate) fn scan_indexed_files<F>(
    agent: &AgentId,
    files: Vec<PathBuf>,
    mut index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
    scanner: F,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool)
where
    F: Fn(&Path, i64, u64) -> Option<HistoryEntry> + Sync,
{
    let recs = collect_records(files);
    let mut entries = Vec::new();
    let mut to_scan = Vec::new();
    let mut hit_cache = false;
    let legacy_tool = agent.legacy_tool_fallback();

    for r in recs {
        let pstr = r.path.to_string_lossy().to_string();
        if let Some(cached_row) = index.remove(&pstr) {
            if cached_row.mtime_ms == r.mtime_ms && cached_row.size == r.size {
                hit_cache = true;
                if cached_row.valid {
                    entries.push((
                        HistoryEntry {
                            agent: Some(agent.clone()),
                            tool: legacy_tool,
                            id: cached_row.id,
                            cwd: cached_row.cwd,
                            title: cached_row.title,
                            updated_at: cached_row.updated_at,
                            message_count: cached_row.message_count,
                            readable: cached_row.readable,
                            imported_session_id: None,
                            project_root: None,
                            branch: None,
                            file_size: Some(r.size),
                            noise: false,
                        },
                        r.path,
                    ));
                }
                continue;
            }
        }
        // Skip files whose mtime is strictly older than `since_ms` when uncached
        if let Some(since) = since_ms {
            if r.mtime_ms < since {
                continue;
            }
        }
        to_scan.push(r);
    }

    let stale_paths: Vec<String> = index.into_keys().collect();
    let mut upserts = Vec::with_capacity(to_scan.len());

    if !to_scan.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 6)
            .min(to_scan.len());
        let chunk_size = to_scan.len().div_ceil(workers);
        let scanned: Vec<ScannedFile> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for chunk in to_scan.chunks(chunk_size) {
                let sc = &scanner;
                handles.push(s.spawn(move || {
                    chunk
                        .iter()
                        .map(|r| ScannedFile {
                            path: r.path.to_string_lossy().to_string(),
                            mtime_ms: r.mtime_ms,
                            size: r.size,
                            entry: sc(&r.path, r.mtime_ms, r.size),
                        })
                        .collect::<Vec<_>>()
                }));
            }
            let mut merged = Vec::with_capacity(to_scan.len());
            for h in handles {
                if let Ok(part) = h.join() {
                    merged.extend(part);
                }
            }
            merged
        });

        for sf in scanned {
            let path_buf = PathBuf::from(&sf.path);
            match sf.entry {
                Some(mut e) => {
                    e.file_size = Some(sf.size);
                    upserts.push(CachedHistoryRow {
                        path: sf.path,
                        mtime_ms: sf.mtime_ms,
                        size: sf.size,
                        valid: true,
                        id: e.id.clone(),
                        cwd: e.cwd.clone(),
                        title: e.title.clone(),
                        updated_at: e.updated_at,
                        message_count: e.message_count,
                        readable: e.readable,
                    });
                    entries.push((e, path_buf));
                }
                None => {
                    upserts.push(CachedHistoryRow {
                        path: sf.path,
                        mtime_ms: sf.mtime_ms,
                        size: sf.size,
                        valid: false,
                        id: String::new(),
                        cwd: String::new(),
                        title: String::new(),
                        updated_at: sf.mtime_ms,
                        message_count: None,
                        readable: false,
                    });
                }
            }
        }
    }

    (entries, upserts, stale_paths, hit_cache)
}

/// Read the tail `window` bytes of a file cleanly starting from the first complete line.
pub(crate) fn read_tail_lines_window(f: &mut File, size: u64, window: u64) -> Vec<String> {
    if size == 0 {
        return vec![];
    }
    let start = size.saturating_sub(window);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return vec![];
    }
    let mut reader = BufReader::new(f);
    if start > 0 {
        let mut discard = String::new();
        let _ = reader.read_line(&mut discard);
    }
    reader.lines().map_while(Result::ok).collect()
}

/// `<root>/<dir>/*.jsonl`
pub(crate) fn jsonl_files(root: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    let Ok(dirs) = std::fs::read_dir(root) else {
        return v;
    };
    for d in dirs.flatten() {
        if let Ok(files) = std::fs::read_dir(d.path()) {
            for f in files.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    v.push(p);
                }
            }
        }
    }
    v
}

pub(crate) fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    if depth > 5 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_jsonl(&p, out, depth + 1);
        } else if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

pub(crate) fn projects_root(dir: &str) -> PathBuf {
    crate::paths::home().join(dir).join("projects")
}

pub(crate) fn find_jsonl_by_stem(root: &Path, id: &str) -> Option<PathBuf> {
    jsonl_files(root)
        .into_iter()
        .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id))
}

pub(crate) fn newest_matching_file<I: IntoIterator<Item = PathBuf>>(files: I) -> Option<PathBuf> {
    files
        .into_iter()
        .max_by_key(|p| file_meta_pair(p).map(|(m, _)| m).unwrap_or(0))
}

pub(crate) fn find_projects_file_in(projects_dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    let file = format!("{id}.jsonl");
    let rd = std::fs::read_dir(projects_dir).ok()?;
    newest_matching_file(
        rd.flatten()
            .map(|d| d.path().join(&file))
            .filter(|p| p.is_file()),
    )
}

pub(crate) fn file_contains_needle(path: &Path, needle: &str) -> bool {
    let Ok(f) = File::open(path) else { return false };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .any(|l| l.contains(needle))
}

pub(crate) fn subagent_source_label(p: &Path) -> Option<String> {
    let name = p.file_name()?.to_str()?;
    if let Some(parent) = p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) {
        if parent == "subagents" || parent == "tasks" {
            return Some(format!("{parent}/{name}"));
        }
    }
    Some(name.to_string())
}

pub(crate) fn push_tail_event(
    buf: &mut std::collections::VecDeque<Event>,
    seq: &mut i64,
    ts: i64,
    body: EventBody,
    cap: usize,
    truncated: &mut bool,
) {
    *seq += 1;
    if cap > 0 && buf.len() >= cap {
        buf.pop_front();
        *truncated = true;
    }
    buf.push_back(Event { seq: *seq, ts, body });
}

// ---------------- Generic ACP single-flight `session/list` ----------------

pub(crate) async fn list_acp_singleflight(
    agent: &AgentId,
    account_key: &str,
    program: &Path,
    acp_args: &[String],
    env_set: &std::collections::BTreeMap<String, String>,
    env_unset: &[String],
    explicit_auth: Option<&str>,
    store: Option<&Store>,
) -> Result<Vec<HistoryEntry>> {
    let map = ACP_INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (agent.as_str().to_string(), account_key.to_string());
    enum Role {
        Leader(tokio::sync::watch::Sender<Option<AcpWaitResult>>, AcpInflightGuard),
        Follower(AcpInflightRx),
    }
    let role = {
        let mut g = map.lock().unwrap();
        if let Some(rx) = g.get(&key) {
            Role::Follower(rx.clone())
        } else {
            let (tx, rx) = tokio::sync::watch::channel(None);
            g.insert(key.clone(), rx);
            Role::Leader(tx, AcpInflightGuard { key: key.clone() })
        }
    };
    match role {
        Role::Follower(mut rx) => {
            let waited = tokio::time::timeout(Duration::from_secs(25), rx.wait_for(|v| v.is_some()))
                .await
                .map_err(|_| {
                    AppError::timeout(
                        "history.acpProbeTimeout",
                        "Timed out waiting for concurrent ACP probe",
                    )
                })?
                .map_err(|_| {
                    AppError::i18n(
                        "history.acpProbeCancelled",
                        "Concurrent ACP probe was cancelled",
                    )
                })?;
            match waited.as_ref().expect("wait_for guarantees Some") {
                Ok(entries) => Ok(entries.clone()),
                Err(msg) => Err(anyhow!("{msg}")),
            }
        }
        Role::Leader(tx, _guard) => {
            let res = list_acp(agent, program, acp_args, env_set, env_unset, explicit_auth).await;
            if let (Ok(entries), Some(s)) = (&res, store) {
                let _ = s.save_history_acp_cache(agent.as_str(), account_key, now_ms(), entries);
            }
            let shared: AcpWaitResult = match &res {
                Ok(entries) => Ok(entries.clone()),
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send(Some(shared));
            res
        }
    }
}

/// Start a short-lived ACP subprocess to call `session/list`.
async fn list_acp(
    agent: &AgentId,
    program: &Path,
    acp_args: &[String],
    env_set: &std::collections::BTreeMap<String, String>,
    env_unset: &[String],
    explicit_auth: Option<&str>,
) -> Result<Vec<HistoryEntry>> {
    let home = crate::paths::home();
    let mut p = crate::adapters::JsonProc::spawn_with_env(program, acp_args, &home, env_set, env_unset)?;
    let legacy_tool = agent.legacy_tool_fallback();
    let fut = async {
        p.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}}))
            .await?;
        let mut entries = vec![];
        let mut next_id = 10;
        while let Some(line) = p.stdout.next_line().await? {
            let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            match v["id"].as_u64() {
                Some(1) => {
                    if v["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_null() {
                        break;
                    }
                    if let Some(m) = explicit_auth {
                        p.send(&json!({"jsonrpc":"2.0","id":2,"method":"authenticate","params":{"methodId":m}}))
                            .await?;
                    } else {
                        p.send(&json!({"jsonrpc":"2.0","id":next_id,"method":"session/list","params":{}}))
                            .await?;
                    }
                }
                Some(2) => {
                    if v.get("error").is_some() {
                        break;
                    }
                    p.send(&json!({"jsonrpc":"2.0","id":next_id,"method":"session/list","params":{}}))
                        .await?;
                }
                Some(id) if id == next_id => {
                    if v.get("error").is_some() {
                        break;
                    }
                    let r = &v["result"];
                    for s in r["sessions"].as_array().into_iter().flatten() {
                        entries.push(HistoryEntry {
                            agent: Some(agent.clone()),
                            tool: legacy_tool,
                            id: s["sessionId"].as_str().unwrap_or("").to_string(),
                            cwd: s["cwd"].as_str().unwrap_or("").to_string(),
                            title: truncate(s["title"].as_str().unwrap_or(""), 100),
                            updated_at: s["updatedAt"].as_str().and_then(parse_iso).unwrap_or(0),
                            message_count: None,
                            readable: false,
                            imported_session_id: None,
                            project_root: None,
                            branch: None,
                            file_size: None,
                            noise: false,
                        });
                    }
                    let next_page = r["nextCursor"].as_str().map(str::to_string);
                    if next_page.is_none() || entries.len() > 500 {
                        break;
                    }
                    next_id += 1;
                    p.send(&json!({"jsonrpc":"2.0","id":next_id,"method":"session/list",
                        "params":{"cursor":next_page}}))
                        .await?;
                }
                _ => {}
            }
        }
        anyhow::Ok(entries)
    };
    let res = tokio::time::timeout(Duration::from_secs(20), fut).await;
    let _ = p.child.start_kill();
    Ok(res??)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_worktree_git_file_resolves_main_repo_without_subprocess() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main-repo");
        let git_main = main.join(".git");
        let wt_git = git_main.join("worktrees").join("feat-x");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();

        let wt = dir.path().join("wt-feat-x");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        let (root, branch) = resolve_project_info(&wt.to_string_lossy());
        let expected = main
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string();
        assert_eq!(root.as_deref(), Some(expected.as_str()));
        assert_eq!(branch.as_deref(), Some("feat/x"));
    }

    #[test]
    fn dedup_keeps_newer_copy() {
        let dir = tempfile::tempdir().unwrap();
        let older_p = dir.path().join("host/rollout-2026-11-01-tid-1.jsonl");
        let newer_p = dir.path().join("acct/rollout-2026-11-02-tid-1.jsonl");
        std::fs::create_dir_all(older_p.parent().unwrap()).unwrap();
        std::fs::create_dir_all(newer_p.parent().unwrap()).unwrap();
        std::fs::write(&older_p, "{}\n").unwrap();
        std::fs::write(&newer_p, "{}\n").unwrap();

        let mk = |updated_at: i64, title: &str| HistoryEntry {
            agent: Some(AgentId::builtin("sample-agent")),
            tool: ToolKind::Acp,
            id: "tid-1".into(),
            cwd: "/repo/app".into(),
            title: title.into(),
            updated_at,
            message_count: Some(2),
            readable: true,
            imported_session_id: None,
            project_root: None,
            branch: None,
            file_size: Some(3),
            noise: false,
        };
        let deduped = deduplicate_history_entries(vec![
            (mk(2000, "Newer Copy"), Some(newer_p.clone())),
            (mk(1000, "Older Copy"), Some(older_p.clone())),
        ]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].0.title, "Newer Copy");
        assert_eq!(deduped[0].1.as_ref(), Some(&newer_p));
    }

    #[tokio::test]
    async fn acp_inflight_watch_shares_fresh_result_with_concurrent_waiters() {
        let key = ("sample-acp".to_string(), format!("test-{}", uuid::Uuid::new_v4()));
        let (tx, rx) = tokio::sync::watch::channel(None);
        {
            let map = ACP_INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
            map.lock().unwrap().insert(key.clone(), rx);
        }
        let _guard = AcpInflightGuard { key: key.clone() };
        let mut follower_rx = ACP_INFLIGHT
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .clone();

        let waiter = tokio::spawn(async move {
            let v = follower_rx.wait_for(|x| x.is_some()).await.unwrap();
            v.as_ref().unwrap().clone().unwrap()
        });

        let entry = HistoryEntry {
            agent: Some(AgentId::builtin("sample-acp")),
            tool: ToolKind::Acp,
            id: "shared-1".into(),
            cwd: "/repo/shared".into(),
            title: "Shared ACP".into(),
            updated_at: 1_700_000_000_000,
            message_count: None,
            readable: false,
            imported_session_id: None,
            project_root: None,
            branch: None,
            file_size: None,
            noise: false,
        };
        let _ = tx.send(Some(Ok(vec![entry])));
        let got = waiter.await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "shared-1");
    }
}
