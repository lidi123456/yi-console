//! Import history sessions saved by each tool.
//! - Claude Code: ~/.claude/projects/*/<id>.jsonl (Head+Tail fast scan + SQLite index)
//! - Codex: ~/.codex/sessions/**/rollout-*.jsonl (Head+Tail fast scan + SQLite index)
//! - Qoder: ~/.qoder/projects/*/<id>.jsonl (Claude-compatible layout)
//! - CodeBuddy: ~/.codebuddy/projects/*/<id>.jsonl (Head+Tail fast scan + SQLite index)
//! - Kiro: ~/.kiro/sessions/cli/*.json direct metadata reader (with CLI fallback)
//! - Cursor: ~/.cursor/{acp-sessions,chats}/*/meta.json direct metadata reader + ACP cache merge
//! - Antigravity: SQLite ACP cache + non-blocking single-flight ACP session/list sync

use crate::adapters::{claude, codex};
use crate::store::{CachedHistoryRow, Store};
use crate::util::{now_ms, parse_iso, truncate};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use yi_proto::*;

const SMALL_FILE_THRESHOLD: u64 = 256 * 1024;
const HEAD_SCAN_BUDGET: u64 = 512 * 1024;
const HEAD_FALLBACK_BUDGET: u64 = 2 * 1024 * 1024;
const TAIL_SCAN_WINDOWS: &[u64] = &[64 * 1024, 256 * 1024, 1024 * 1024];
const ACP_CACHE_TTL_MS: i64 = 60_000;
const GIT_META_CACHE_TTL: Duration = Duration::from_secs(60);

type AcpWaitResult = std::result::Result<Vec<HistoryEntry>, String>;
type AcpInflightRx = tokio::sync::watch::Receiver<Option<AcpWaitResult>>;

struct AcpInflightGuard {
    key: (ToolKind, String),
}

impl Drop for AcpInflightGuard {
    fn drop(&mut self) {
        if let Some(map) = ACP_INFLIGHT.get() {
            map.lock().unwrap().remove(&self.key);
        }
    }
}

static PATH_CACHE: Mutex<Option<HashMap<(ToolKind, String), PathBuf>>> = Mutex::new(None);
static GIT_META_CACHE: Mutex<Option<HashMap<String, (Instant, Option<String>, Option<String>)>>> = Mutex::new(None);
static ACP_INFLIGHT: OnceLock<Mutex<HashMap<(ToolKind, String), AcpInflightRx>>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
pub struct HistoryListOpts {
    pub tool: Option<ToolKind>,
    pub cwd: Option<String>,
    pub since_ms: Option<i64>,
    pub limit: Option<usize>,
    pub include_noise: bool,
    pub refresh: bool,
    pub cached_first: bool,
    pub local_only: bool,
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

fn file_meta_pair(p: &Path) -> Option<(i64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some((mtime, m.len()))
}

fn remember_path(tool: ToolKind, id: &str, p: &Path) {
    if id.is_empty() {
        return;
    }
    PATH_CACHE
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert((tool, id.to_string()), p.to_path_buf());
}

fn lookup_cached_path(tool: ToolKind, id: &str) -> Option<PathBuf> {
    let p = PATH_CACHE
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&(tool, id.to_string())).cloned())?;
    p.is_file().then_some(p)
}

/// Legacy signature preserved for terminal session inference (`hub/terminal.rs`).
pub async fn list(
    tool: Option<ToolKind>,
    settings: &DaemonSettings,
    accounts: Option<&crate::accounts::AccountManager>,
) -> Vec<HistoryEntry> {
    let opts = HistoryListOpts {
        tool,
        include_noise: true,
        refresh: true,
        cached_first: false,
        ..Default::default()
    };
    let imported = HashMap::new();
    list_query_with_store(opts, None, settings, accounts, &imported)
        .await
        .entries
}

/// Full 3-tier history query used by `history.list` RPC.
pub async fn list_query(
    opts: HistoryListOpts,
    store: &Store,
    settings: &DaemonSettings,
    accounts: Option<&crate::accounts::AccountManager>,
    imported_map: &HashMap<(ToolKind, Option<String>, String), String>,
) -> HistoryListResponse {
    list_query_with_store(opts, Some(store), settings, accounts, imported_map).await
}

async fn list_query_with_store(
    opts: HistoryListOpts,
    store: Option<&Store>,
    settings: &DaemonSettings,
    accounts: Option<&crate::accounts::AccountManager>,
    imported_map: &HashMap<(ToolKind, Option<String>, String), String>,
) -> HistoryListResponse {
    let t0 = Instant::now();
    let want = |t: ToolKind| opts.tool.map(|x| x == t).unwrap_or(true);
    let mut raw: Vec<(HistoryEntry, Option<PathBuf>)> = vec![];
    let mut from_cache = false;
    let mut syncing = false;

    // File-backed local tools (Claude, Codex, Qoder, CodeBuddy, Kiro, Cursor local)
    let want_claude = want(ToolKind::Claude);
    let want_codex = want(ToolKind::Codex);
    let want_qoder = want(ToolKind::Qoder) && crate::tools::resolve(ToolKind::Qoder, settings).is_some();
    let want_codebuddy = want(ToolKind::Codebuddy) && crate::tools::resolve(ToolKind::Codebuddy, settings).is_some();
    let want_kiro = want(ToolKind::Kiro);
    let want_cursor = want(ToolKind::Cursor);
    let want_agy = want(ToolKind::Antigravity);
    let want_opencode = want(ToolKind::Opencode);
    let want_pi = want(ToolKind::Pi);

    if want_claude {
        let index = store
            .and_then(|s| s.load_history_index(ToolKind::Claude.as_str()).ok())
            .unwrap_or_default();
        let since = opts.since_ms;
        let (entries, upserts, stale, hit_cache) =
            tokio::task::spawn_blocking(move || scan_claude_indexed(index, since))
                .await
                .unwrap_or_default();
        if let Some(s) = store {
            let _ = s.upsert_history_index_batch(ToolKind::Claude.as_str(), &upserts, &stale);
        }
        from_cache |= hit_cache;
        raw.extend(entries.into_iter().map(|(e, p)| (e, Some(p))));
    }

    if want_codex {
        let index = store
            .and_then(|s| s.load_history_index(ToolKind::Codex.as_str()).ok())
            .unwrap_or_default();
        let since = opts.since_ms;
        let (entries, upserts, stale, hit_cache) =
            tokio::task::spawn_blocking(move || scan_codex_indexed(index, since))
                .await
                .unwrap_or_default();
        if let Some(s) = store {
            let _ = s.upsert_history_index_batch(ToolKind::Codex.as_str(), &upserts, &stale);
        }
        from_cache |= hit_cache;
        raw.extend(entries.into_iter().map(|(e, p)| (e, Some(p))));
    }

    if want_qoder {
        let index = store
            .and_then(|s| s.load_history_index(ToolKind::Qoder.as_str()).ok())
            .unwrap_or_default();
        let since = opts.since_ms;
        let (entries, upserts, stale, hit_cache) =
            tokio::task::spawn_blocking(move || scan_qoder_indexed(index, since))
                .await
                .unwrap_or_default();
        if let Some(s) = store {
            let _ = s.upsert_history_index_batch(ToolKind::Qoder.as_str(), &upserts, &stale);
        }
        from_cache |= hit_cache;
        raw.extend(entries.into_iter().map(|(e, p)| (e, Some(p))));
    }

    if want_codebuddy {
        let index = store
            .and_then(|s| s.load_history_index(ToolKind::Codebuddy.as_str()).ok())
            .unwrap_or_default();
        let since = opts.since_ms;
        let (entries, upserts, stale, hit_cache) =
            tokio::task::spawn_blocking(move || scan_codebuddy_indexed(index, since))
                .await
                .unwrap_or_default();
        if let Some(s) = store {
            let _ = s.upsert_history_index_batch(ToolKind::Codebuddy.as_str(), &upserts, &stale);
        }
        from_cache |= hit_cache;
        raw.extend(entries.into_iter().map(|(e, p)| (e, Some(p))));
    }

    if want_kiro {
        let index = store
            .and_then(|s| s.load_history_index(ToolKind::Kiro.as_str()).ok())
            .unwrap_or_default();
        let has_local_dir = kiro_cli_dir().is_dir();
        if has_local_dir {
            let since = opts.since_ms;
            let (entries, upserts, stale, hit_cache) =
                tokio::task::spawn_blocking(move || scan_kiro_indexed(index, since))
                    .await
                    .unwrap_or_default();
            if let Some(s) = store {
                let _ = s.upsert_history_index_batch(ToolKind::Kiro.as_str(), &upserts, &stale);
            }
            from_cache |= hit_cache;
            if !entries.is_empty() || opts.local_only || !opts.refresh {
                raw.extend(entries.into_iter().map(|(e, p)| (e, Some(p))));
            } else if let Some(p) = crate::tools::resolve(ToolKind::Kiro, settings) {
                raw.extend(
                    list_kiro(&p)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|e| (e, None)),
                );
            }
        } else if !opts.local_only {
            if let Some(p) = crate::tools::resolve(ToolKind::Kiro, settings) {
                raw.extend(
                    list_kiro(&p)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|e| (e, None)),
                );
            }
        }
    }

    if want_cursor {
        let mut local_entries = tokio::task::spawn_blocking(list_cursor_local)
            .await
            .unwrap_or_default();
        let resolved = accounts.and_then(|a| a.resolve(ToolKind::Cursor, None));
        let account_key = resolved
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_else(|| "default".to_string());
        let cached_acp = store.and_then(|s| {
            s.load_history_acp_cache(ToolKind::Cursor.as_str(), &account_key)
                .ok()
                .flatten()
        });
        let now = now_ms();
        let cache_fresh = cached_acp
            .as_ref()
            .is_some_and(|(ts, _)| now.saturating_sub(*ts) < ACP_CACHE_TTL_MS);
        if let Some((_, acp_entries)) = cached_acp {
            merge_cursor_acp_metadata(&mut local_entries, &acp_entries);
            from_cache = true;
        }
        if !opts.local_only {
            if let Some(p) = crate::tools::resolve(ToolKind::Cursor, settings) {
                if opts.refresh || !opts.cached_first {
                    if let (Some(mgr), Some(res)) = (accounts, &resolved) {
                        if res.auth_kind == AccountAuthKind::Oauth {
                            mgr.restore_cursor_oauth_if_api_key_polluted(&res.id);
                        }
                    }
                    let env = resolved.as_ref().map(|r| r.env.clone()).unwrap_or_default();
                    let unset = resolved.as_ref().map(|r| r.env_unset.clone()).unwrap_or_default();
                    if let Ok(acp_entries) = list_acp_singleflight(
                        ToolKind::Cursor,
                        &account_key,
                        &p,
                        &env,
                        &unset,
                        None,
                        store,
                    )
                    .await
                    {
                        merge_cursor_acp_metadata(&mut local_entries, &acp_entries);
                    }
                } else if !cache_fresh {
                    syncing = true;
                }
            }
        }
        raw.extend(local_entries.into_iter().map(|e| (e, None)));
    }

    if want_agy {
        if let Some(p) = crate::tools::resolve(ToolKind::Antigravity, settings) {
            let resolved = accounts.and_then(|a| a.resolve(ToolKind::Antigravity, None));
            let account_key = resolved
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_else(|| "default".to_string());
            let cached_acp = store.and_then(|s| {
                s.load_history_acp_cache(ToolKind::Antigravity.as_str(), &account_key)
                    .ok()
                    .flatten()
            });
            let now = now_ms();
            let cache_fresh = cached_acp
                .as_ref()
                .is_some_and(|(ts, _)| now.saturating_sub(*ts) < ACP_CACHE_TTL_MS);

            if opts.local_only {
                if let Some((_, entries)) = cached_acp {
                    raw.extend(entries.into_iter().map(|e| (e, None)));
                    from_cache = true;
                }
            } else if opts.cached_first && !opts.refresh {
                if let Some((_, entries)) = cached_acp {
                    raw.extend(entries.into_iter().map(|e| (e, None)));
                    from_cache = true;
                    if !cache_fresh {
                        syncing = true;
                    }
                } else {
                    syncing = true;
                }
            } else {
                let env = resolved.as_ref().map(|r| r.env.clone()).unwrap_or_default();
                let unset = resolved.as_ref().map(|r| r.env_unset.clone()).unwrap_or_default();
                let auth_method = resolved.and_then(|r| r.auth_method);
                if let Ok(entries) = list_acp_singleflight(
                    ToolKind::Antigravity,
                    &account_key,
                    &p,
                    &env,
                    &unset,
                    auth_method.as_deref(),
                    store,
                )
                .await
                {
                    raw.extend(entries.into_iter().map(|e| (e, None)));
                } else if let Some((_, entries)) = cached_acp {
                    raw.extend(entries.into_iter().map(|e| (e, None)));
                    from_cache = true;
                }
            }
        }
    }

    if want_opencode {
        if let Some(db_path) = crate::adapters::acp::opencode::opencode_db_path() {
            let since = opts.since_ms;
            let entries = tokio::task::spawn_blocking(move || list_opencode_db(&db_path, since))
                .await
                .unwrap_or_default();
            raw.extend(entries.into_iter().map(|e| (e, None)));
        } else if !opts.local_only {
            if let Some(p) = crate::tools::resolve(ToolKind::Opencode, settings) {
                let account_key = "default".to_string();
                if let Ok(entries) = list_acp_singleflight(
                    ToolKind::Opencode,
                    &account_key,
                    &p,
                    &Default::default(),
                    &[],
                    None,
                    store,
                )
                .await
                {
                    raw.extend(entries.into_iter().map(|e| (e, None)));
                }
            }
        }
    }

    if want_pi {
        let index = store
            .and_then(|s| s.load_history_index(ToolKind::Pi.as_str()).ok())
            .unwrap_or_default();
        let since = opts.since_ms;
        let (entries, upserts, stale, hit_cache) =
            tokio::task::spawn_blocking(move || scan_pi_indexed(index, since))
                .await
                .unwrap_or_default();
        if let Some(s) = store {
            let _ = s.upsert_history_index_batch(ToolKind::Pi.as_str(), &upserts, &stale);
        }
        from_cache |= hit_cache;
        raw.extend(entries.into_iter().map(|(e, p)| (e, Some(p))));
    }

    // Deduplicate same (tool, id) entries if multiple roots/sources surfaced the same id,
    // carrying along the winning source path so PATH_CACHE points to the selected copy.
    let deduped = deduplicate_history_entries(raw);

    for (entry, path) in &deduped {
        if let Some(p) = path {
            remember_path(entry.tool, &entry.id, p);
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
        if let Some(sid) = imported_map.get(&(e.tool, None, e.id.clone())) {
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

/// Deduplicate same `(tool, id)` entries across roots/accounts, keeping the newest entry and source path.
fn deduplicate_history_entries(
    raw: Vec<(HistoryEntry, Option<PathBuf>)>,
) -> Vec<(HistoryEntry, Option<PathBuf>)> {
    let mut seen: HashMap<(ToolKind, String), usize> = HashMap::new();
    let mut deduped: Vec<(HistoryEntry, Option<PathBuf>)> = Vec::with_capacity(raw.len());
    for (entry, path) in raw {
        let key = (entry.tool, entry.id.clone());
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

fn session_not_found(tool: &str, id: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "history.sessionNotFound",
        format!("{tool} session not found: {id}"),
    )
    .param("tool", tool)
    .param("id", id)
    .into()
}

/// Read conversation events using `data_dir` first when targeting an isolated account profile.
pub fn read_in(tool: ToolKind, id: &str, data_dir: Option<&Path>) -> Result<Vec<EventBody>> {
    match tool {
        ToolKind::Claude => {
            let p = find_tool_file_in(tool, id, data_dir)
                .ok_or_else(|| session_not_found("Claude", id))?;
            read_claude_limited(&p, None).map(|(evs, _)| evs)
        }
        ToolKind::Codex => {
            let p = find_tool_file_in(tool, id, data_dir)
                .ok_or_else(|| session_not_found("Codex", id))?;
            read_codex_limited(&p, None).map(|(evs, _)| evs)
        }
        ToolKind::Qoder => {
            let p = find_tool_file_in(tool, id, data_dir)
                .ok_or_else(|| session_not_found("Qoder", id))?;
            read_claude_limited(&p, None).map(|(evs, _)| evs)
        }
        _ => read(tool, id),
    }
}

pub fn read(tool: ToolKind, id: &str) -> Result<Vec<EventBody>> {
    read_limited(tool, id, None).map(|(evs, _, _)| evs)
}

/// Read conversation events for preview or import, with an optional event cap to protect large logs.
pub fn read_limited(
    tool: ToolKind,
    id: &str,
    max_events: Option<usize>,
) -> Result<(Vec<EventBody>, bool, Option<u64>)> {
    match tool {
        ToolKind::Claude => {
            let p = find_claude_file(id).ok_or_else(|| session_not_found("Claude", id))?;
            let size = std::fs::metadata(&p).ok().map(|m| m.len());
            let (evs, truncated) = read_claude_limited(&p, max_events)?;
            Ok((evs, truncated, size))
        }
        ToolKind::Codex => {
            let p = find_codex_file(id).ok_or_else(|| session_not_found("Codex", id))?;
            let size = std::fs::metadata(&p).ok().map(|m| m.len());
            let (evs, truncated) = read_codex_limited(&p, max_events)?;
            Ok((evs, truncated, size))
        }
        ToolKind::Qoder => {
            let p = find_qoder_file(id).ok_or_else(|| session_not_found("Qoder", id))?;
            let size = std::fs::metadata(&p).ok().map(|m| m.len());
            let (evs, truncated) = read_claude_limited(&p, max_events)?;
            Ok((evs, truncated, size))
        }
        ToolKind::Opencode => {
            let db = crate::adapters::acp::opencode::opencode_db_path()
                .ok_or_else(|| session_not_found("OpenCode", id))?;
            let size = std::fs::metadata(&db).ok().map(|m| m.len());
            let (evs, truncated) = read_opencode_db_limited(&db, id, max_events)?;
            Ok((evs, truncated, size))
        }
        ToolKind::Pi => {
            let p = find_pi_file(id).ok_or_else(|| session_not_found("Pi", id))?;
            let size = std::fs::metadata(&p).ok().map(|m| m.len());
            let (evs, truncated) = read_pi_limited(&p, max_events)?;
            Ok((evs, truncated, size))
        }
        _ => Err(AppError::unsupported(
            "history.resumeRequiredToView",
            "Resume this session to view history for this tool",
        )
        .into()),
    }
}

// ---------------- Path normalization, Git project resolution, noise filter ----------------

fn norm_dir(p: &str) -> String {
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
    if under_dir(&nc, "/tmp") || under_dir(&nc, "/private/tmp") || under_dir(&nc, "/var/folders") {
        return true;
    }
    let sys_tmp = norm_dir(&std::env::temp_dir().to_string_lossy());
    if !sys_tmp.is_empty() && under_dir(&nc, &sys_tmp) {
        return true;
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

// ---------------- Indexed parallel scanner helper ----------------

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

fn scan_indexed_files<F>(
    tool: ToolKind,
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

    for r in recs {
        let pstr = r.path.to_string_lossy().to_string();
        if let Some(cached_row) = index.remove(&pstr) {
            if cached_row.mtime_ms == r.mtime_ms && cached_row.size == r.size {
                hit_cache = true;
                if cached_row.valid {
                    entries.push((
                        HistoryEntry {
                            tool,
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
fn read_tail_lines_window(f: &mut File, size: u64, window: u64) -> Vec<String> {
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

// ---------------- Claude ----------------

pub(crate) fn claude_root() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::paths::home().join(".claude"))
        .join("projects")
}

/// All Claude projects directories (host default plus every managed account profile).
pub(crate) fn claude_roots() -> Vec<PathBuf> {
    let mut roots = vec![claude_root()];
    let acct_dir = crate::paths::base_dir().join("accounts").join("claude");
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let p = e.path().join("home").join("projects");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
}

fn claude_files() -> Vec<PathBuf> {
    claude_roots().into_iter().flat_map(|r| jsonl_files(&r)).collect()
}

/// `<root>/<dir>/*.jsonl`
fn jsonl_files(root: &Path) -> Vec<PathBuf> {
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

/// Whether the Claude session log exists (it isn't created if the terminal was opened and closed without saying anything)
pub fn claude_session_exists(id: &str) -> bool {
    find_claude_file(id).is_some()
}

/// If a tool was opened in the terminal and exited without anything said, it leaves no session record, so --resume won't work and a new session must be started with the same id.
/// Claude, Qoder and CodeBuddy all store sessions as `<config dir>/projects/<dir>/<id>.jsonl`
pub fn tool_session_exists(tool: ToolKind, id: &str) -> bool {
    let dir = match tool {
        ToolKind::Claude => return claude_session_exists(id),
        ToolKind::Qoder => return find_qoder_file(id).is_some(),
        ToolKind::Pi => return find_pi_file(id).is_some(),
        ToolKind::Codebuddy => ".codebuddy",
        _ => return true,
    };
    let root = projects_root(dir);
    let file = format!("{id}.jsonl");
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .any(|d| d.path().join(&file).is_file())
}

fn projects_root(dir: &str) -> PathBuf {
    crate::paths::home().join(dir).join("projects")
}

pub(crate) fn qoder_root() -> PathBuf {
    std::env::var("QODER_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::paths::home().join(".qoder"))
        .join("projects")
}

/// All Qoder projects directories (host default plus every managed account's `QODER_CONFIG_DIR`)
pub(crate) fn qoder_roots() -> Vec<PathBuf> {
    let mut roots = vec![qoder_root()];
    let acct_dir = crate::paths::base_dir().join("accounts").join("qoder");
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let p = e.path().join("home").join("projects");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
}

fn qoder_files() -> Vec<PathBuf> {
    qoder_roots().into_iter().flat_map(|r| jsonl_files(&r)).collect()
}

pub(crate) fn codebuddy_root() -> PathBuf {
    projects_root(".codebuddy")
}

pub(crate) fn find_jsonl_by_stem(root: &Path, id: &str) -> Option<PathBuf> {
    jsonl_files(root)
        .into_iter()
        .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id))
}

pub(crate) fn find_codebuddy_file(id: &str) -> Option<PathBuf> {
    find_jsonl_by_stem(&codebuddy_root(), id)
}

pub(crate) fn antigravity_brain_root() -> PathBuf {
    crate::paths::home()
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
}

/// One transcript file per Antigravity brain conversation directory (preferring `transcript.jsonl`, falling back to `transcript_full.jsonl`).
pub(crate) fn antigravity_transcript_files(root: &Path, since_ms: i64) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return vec![];
    };
    let mut out = vec![];
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(conv_id) = dir.file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let logs_dir = dir.join(".system_generated").join("logs");
        let compact = logs_dir.join("transcript.jsonl");
        let full = logs_dir.join("transcript_full.jsonl");
        let path = if compact.is_file() {
            compact
        } else if full.is_file() {
            full
        } else {
            continue;
        };
        if since_ms > 0 {
            let keep = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64 >= since_ms)
                .unwrap_or(true);
            if !keep {
                continue;
            }
        }
        out.push((conv_id.to_string(), path));
    }
    out
}

/// Qoder session files have the same format as Claude's, so reuse the Claude parser
pub(crate) fn find_qoder_file(id: &str) -> Option<PathBuf> {
    if let Some(p) = lookup_cached_path(ToolKind::Qoder, id) {
        return Some(p);
    }
    let p = newest_matching_file(
        qoder_files()
            .into_iter()
            .filter(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id)),
    )?;
    remember_path(ToolKind::Qoder, id, &p);
    Some(p)
}

fn newest_matching_file<I: IntoIterator<Item = PathBuf>>(files: I) -> Option<PathBuf> {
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

fn scan_qoder_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    scan_indexed_files(ToolKind::Qoder, qoder_files(), index, since_ms, |p, mt, sz| {
        scan_claude_fast(p, mt, sz).map(|mut e| {
            e.tool = ToolKind::Qoder;
            e
        })
    })
}

fn scan_codebuddy_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    scan_indexed_files(
        ToolKind::Codebuddy,
        jsonl_files(&codebuddy_root()),
        index,
        since_ms,
        scan_codebuddy_fast,
    )
}

/// CodeBuddy session files: each line is {type:"message", role, content:[{type:"input_text"|"output_text", text}], sessionId, cwd, timestamp(ms)},
/// plus {type:"ai-title", aiTitle}. Only listed here; content is replayed through ACP after "continue session"
#[cfg(test)]
fn scan_codebuddy(p: &Path, mtime: i64) -> Option<HistoryEntry> {
    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    scan_codebuddy_fast(p, mtime, size)
}

fn scan_codebuddy_fast(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let mut f = File::open(p).ok()?;
    let mut id = p.file_stem()?.to_str()?.to_string();
    let mut cwd = String::new();
    let mut first_user: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut count = 0u64;
    let mut last_ts = 0i64;
    let small = size <= SMALL_FILE_THRESHOLD;

    let mut bytes_read = 0u64;
    for line in BufReader::new(&f).lines().map_while(Result::ok) {
        bytes_read += line.len() as u64 + 1;
        if line.contains("\"type\":\"message\"") || line.contains("\"type\":\"ai-title\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if v["type"] == "ai-title" {
                    ai_title = v["aiTitle"].as_str().map(str::to_string);
                } else {
                    if cwd.is_empty() {
                        cwd = v["cwd"].as_str().unwrap_or("").to_string();
                    }
                    if let Some(s) = v["sessionId"].as_str() {
                        id = s.to_string();
                    }
                    if let Some(ts) = v["timestamp"].as_i64() {
                        last_ts = last_ts.max(ts);
                    }
                    let text: String = v["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|c| c["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    match v["role"].as_str() {
                        Some("user")
                            if !v["providerData"]["skipRun"].as_bool().unwrap_or(false)
                                && !text.trim_start().starts_with('<') =>
                        {
                            if !text.trim().is_empty() {
                                count += 1;
                                first_user.get_or_insert(text);
                            }
                        }
                        Some("assistant") if !text.trim().is_empty() => count += 1,
                        _ => {}
                    }
                }
            }
        }
        if !small {
            let have_head = !cwd.is_empty() && first_user.is_some();
            let budget = if first_user.is_some() {
                HEAD_SCAN_BUDGET
            } else {
                HEAD_FALLBACK_BUDGET
            };
            if (have_head && bytes_read >= 64 * 1024) || bytes_read >= budget {
                break;
            }
        }
    }

    if !small {
        let mut saw_tail_ts = false;
        for &win in TAIL_SCAN_WINDOWS {
            for line in read_tail_lines_window(&mut f, size, win) {
                if !line.contains("\"type\":\"message\"") && !line.contains("\"type\":\"ai-title\"") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if v["type"] == "ai-title" {
                    if let Some(s) = v["aiTitle"].as_str() {
                        ai_title = Some(s.to_string());
                    }
                } else if let Some(ts) = v["timestamp"].as_i64() {
                    last_ts = last_ts.max(ts);
                    saw_tail_ts = true;
                }
            }
            if saw_tail_ts || size <= win {
                break;
            }
        }
        if !saw_tail_ts {
            last_ts = last_ts.max(mtime);
        }
    }

    if first_user.is_none() {
        return None;
    }
    Some(HistoryEntry {
        tool: ToolKind::Codebuddy,
        id,
        cwd,
        title: truncate(&ai_title.or(first_user).unwrap_or_default(), 100),
        updated_at: if last_ts > 0 { last_ts } else { mtime },
        message_count: small.then_some(count),
        readable: false,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: false,
    })
}

pub fn tool_session_exists_in(tool: ToolKind, id: &str, data_dir: Option<&Path>) -> bool {
    match (tool, data_dir) {
        (ToolKind::Claude | ToolKind::Qoder, Some(dir)) => {
            find_projects_file_in(&dir.join("projects"), id).is_some()
        }
        (ToolKind::Codex, Some(dir)) => find_codex_file_in(&dir.join("sessions"), id).is_some(),
        (ToolKind::Codex, None) => find_codex_file_in(&codex_root(), id).is_some(),
        _ => tool_session_exists(tool, id),
    }
}

pub(crate) fn find_tool_file_in(
    tool: ToolKind,
    id: &str,
    data_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = data_dir {
        match tool {
            ToolKind::Claude | ToolKind::Qoder => {
                if let Some(p) = find_projects_file_in(&dir.join("projects"), id) {
                    return Some(p);
                }
            }
            ToolKind::Codex => {
                if let Some(p) = find_codex_file_in(&dir.join("sessions"), id) {
                    return Some(p);
                }
            }
            _ => {}
        }
    }
    match tool {
        ToolKind::Claude => find_claude_file(id),
        ToolKind::Codex => find_codex_file(id),
        ToolKind::Qoder => find_qoder_file(id),
        _ => None,
    }
}

/// For "continue with another tool": the session file the tool keeps itself (the new tool reads it directly); None for tools without a readable file (Cursor)
pub fn session_file(tool: ToolKind, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    match tool {
        ToolKind::Claude => find_claude_file(id),
        ToolKind::Codex => find_codex_file(id),
        ToolKind::Qoder => find_qoder_file(id),
        ToolKind::Codebuddy => find_codebuddy_file(id),
        // Kiro's chat (ACP) and terminal UI both log to ~/.kiro/sessions/cli/<id>.jsonl
        ToolKind::Kiro => {
            let p = kiro_cli_dir().join(format!("{id}.jsonl"));
            p.is_file().then_some(p)
        }
        ToolKind::Pi => find_pi_file(id),
        _ => None,
    }
}

/// Tools whose session id is set with --session-id on the first terminal-mode launch
pub fn pins_session_id(tool: ToolKind) -> bool {
    matches!(
        tool,
        ToolKind::Claude | ToolKind::Qoder | ToolKind::Codebuddy | ToolKind::Pi
    )
}

/// A tool session that a terminal-mode process may have created, for `Hub::guess_terminal_session`
#[derive(Debug, Clone)]
pub struct TermCandidate {
    pub id: String,
    pub cwd: String,
    pub started: i64,
    pub pid: Option<u32>,
    pub updated: i64,
}

fn mtime_ms(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// Codex TUI sessions whose rollout was written since `since` (ms). Only `source: cli` (the interactive TUI)
pub fn codex_term_candidates(since: i64) -> Vec<TermCandidate> {
    codex_files()
        .into_iter()
        .filter_map(|p| {
            let updated = mtime_ms(&p)?;
            if updated < since {
                return None;
            }
            let mut first = String::new();
            BufReader::new(File::open(&p).ok()?).read_line(&mut first).ok()?;
            let v: Value = serde_json::from_str(&first).ok()?;
            if v["type"] != "session_meta" {
                return None;
            }
            let m = &v["payload"];
            if !(m["source"].is_null() || m["source"] == "cli") {
                return None;
            }
            Some(TermCandidate {
                id: m["id"].as_str()?.to_string(),
                cwd: m["cwd"].as_str()?.to_string(),
                started: m["timestamp"].as_str().and_then(parse_iso)?,
                pid: None,
                updated,
            })
        })
        .collect()
}

/// Kiro sessions whose .lock names one of `pids`
pub fn kiro_term_candidates(pids: &std::collections::HashSet<u32>) -> Vec<TermCandidate> {
    let dir = kiro_cli_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    rd.filter_map(|e| {
        let p = e.ok()?.path();
        if p.extension()? != "lock" {
            return None;
        }
        let id = p.file_stem()?.to_str()?.to_string();
        let lock: Value = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
        let pid = lock["pid"].as_u64()? as u32;
        if !pids.contains(&pid) {
            return None;
        }
        let meta: Value = std::fs::read_to_string(dir.join(format!("{id}.json")))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let log = dir.join(format!("{id}.jsonl"));
        Some(TermCandidate {
            cwd: meta["cwd"].as_str().unwrap_or("").trim_start_matches(r"\\?\").to_string(),
            started: lock["started_at"].as_str().and_then(parse_iso)?,
            pid: Some(pid),
            updated: mtime_ms(&log).or_else(|| mtime_ms(&p))?,
            id,
        })
    })
    .collect()
}

/// Whether the tool's own session log has a user message
pub fn has_user(tool: ToolKind, id: &str, path: &Path) -> bool {
    match tool {
        ToolKind::Claude | ToolKind::Codex | ToolKind::Qoder | ToolKind::Opencode | ToolKind::Pi => read(tool, id)
            .map(|evs| evs.iter().any(|e| matches!(e, EventBody::UserMessage { .. })))
            .unwrap_or(false),
        _ => {
            let Ok(f) = File::open(path) else { return false };
            let needle = if tool == ToolKind::Kiro { "\"kind\":\"Prompt\"" } else { "\"role\":\"user\"" };
            BufReader::new(f).lines().map_while(Result::ok).any(|l| l.contains(needle))
        }
    }
}

pub(crate) fn find_claude_file(id: &str) -> Option<PathBuf> {
    if let Some(p) = lookup_cached_path(ToolKind::Claude, id) {
        return Some(p);
    }
    let p = newest_matching_file(
        claude_files()
            .into_iter()
            .filter(|p| p.file_stem().and_then(|s| s.to_str()) == Some(id)),
    )?;
    remember_path(ToolKind::Claude, id, &p);
    Some(p)
}

fn scan_claude_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    scan_indexed_files(
        ToolKind::Claude,
        claude_files(),
        index,
        since_ms,
        scan_claude_fast,
    )
}

/// Text the user actually typed (excluding command echoes and system-injected <xxx> blocks)
fn claude_user_text(v: &Value) -> Option<String> {
    if v["isMeta"].as_bool().unwrap_or(false) {
        return None;
    }
    let c = &v["message"]["content"];
    let text = if let Some(s) = c.as_str() {
        s.to_string()
    } else {
        c.as_array()?
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let t = text.trim();
    if t.is_empty() || t.starts_with('<') {
        return None;
    }
    Some(t.to_string())
}

#[cfg(test)]
fn scan_claude(p: &Path, mtime: i64) -> Option<HistoryEntry> {
    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    scan_claude_fast(p, mtime, size)
}

fn scan_claude_fast(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let mut f = File::open(p).ok()?;
    let id = p.file_stem()?.to_str()?.to_string();
    let mut cwd = String::new();
    let mut first_user: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut count = 0u64;
    let mut last_ts = 0i64;
    let small = size <= SMALL_FILE_THRESHOLD;

    let mut bytes_read = 0u64;
    for line in BufReader::new(&f).lines().map_while(Result::ok) {
        bytes_read += line.len() as u64 + 1;
        let is_msg = line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"");
        let is_title = line.contains("\"type\":\"ai-title\"");
        if is_msg || is_title {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                match v["type"].as_str() {
                    Some("ai-title") => ai_title = v["aiTitle"].as_str().map(str::to_string),
                    Some("user") | Some("assistant") => {
                        if !v["isSidechain"].as_bool().unwrap_or(false) {
                            if cwd.is_empty() {
                                cwd = v["cwd"].as_str().unwrap_or("").to_string();
                            }
                            if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                                last_ts = last_ts.max(ts);
                            }
                            if v["type"] == "user" {
                                if let Some(t) = claude_user_text(&v) {
                                    count += 1;
                                    if first_user.is_none() {
                                        first_user = Some(t);
                                    }
                                }
                            } else {
                                count += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if !small {
            let have_head = !cwd.is_empty() && first_user.is_some();
            let budget = if first_user.is_some() {
                HEAD_SCAN_BUDGET
            } else {
                HEAD_FALLBACK_BUDGET
            };
            if (have_head && bytes_read >= 64 * 1024) || bytes_read >= budget {
                break;
            }
        }
    }

    if !small {
        let mut saw_tail_ts = false;
        for &win in TAIL_SCAN_WINDOWS {
            for line in read_tail_lines_window(&mut f, size, win) {
                let is_msg = line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"");
                let is_title = line.contains("\"type\":\"ai-title\"");
                if !is_msg && !is_title {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                match v["type"].as_str() {
                    Some("ai-title") => ai_title = v["aiTitle"].as_str().map(str::to_string),
                    Some("user") | Some("assistant") => {
                        if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                            last_ts = last_ts.max(ts);
                            saw_tail_ts = true;
                        }
                    }
                    _ => {}
                }
            }
            if saw_tail_ts || size <= win {
                break;
            }
        }
        if !saw_tail_ts {
            last_ts = last_ts.max(mtime);
        }
    }

    if count == 0 && first_user.is_none() {
        return None;
    }
    Some(HistoryEntry {
        tool: ToolKind::Claude,
        id,
        cwd,
        title: truncate(&ai_title.or(first_user).unwrap_or_default(), 100),
        updated_at: if last_ts > 0 { last_ts } else { mtime },
        message_count: small.then_some(count),
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: false,
    })
}

fn read_claude_limited(p: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    let f = File::open(p)?;
    let mut out = vec![];
    let mut n: HashMap<String, u32> = HashMap::new();
    let mut truncated = false;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if max_events.is_some_and(|cap| out.len() >= cap) {
            truncated = true;
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["isSidechain"].as_bool().unwrap_or(false) {
            continue;
        }
        match v["type"].as_str() {
            Some("user") => {
                if let Some(t) = claude_user_text(&v) {
                    out.push(EventBody::UserMessage { text: t, images: vec![], origin: None });
                } else {
                    for ev in claude::user_content_events(&v["message"]["content"]) {
                        if matches!(ev, EventBody::ToolResult { .. }) {
                            out.push(ev);
                        }
                    }
                }
            }
            Some("assistant") => {
                let mid = v["message"]["id"]
                    .as_str()
                    .or(v["uuid"].as_str())
                    .unwrap_or("")
                    .to_string();
                for b in v["message"]["content"].as_array().into_iter().flatten() {
                    let c = n.entry(mid.clone()).or_insert(0);
                    *c += 1;
                    out.extend(claude::blocks_to_events(b, &format!("{mid}:{c}")));
                }
            }
            _ => {}
        }
    }
    if let Some(cap) = max_events {
        if out.len() > cap {
            out.truncate(cap);
            truncated = true;
        }
    }
    Ok((out, truncated))
}

// ---------------- Codex ----------------

pub(crate) fn codex_root() -> PathBuf {
    std::env::var("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::paths::home().join(".codex"))
        .join("sessions")
}

/// All Codex sessions directories (host default plus every managed account profile).
pub(crate) fn codex_roots() -> Vec<PathBuf> {
    let mut roots = vec![codex_root()];
    let acct_dir = crate::paths::base_dir().join("accounts").join("codex");
    if let Ok(rd) = std::fs::read_dir(acct_dir) {
        for e in rd.flatten() {
            let p = e.path().join("home").join("sessions");
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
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
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

fn codex_files() -> Vec<PathBuf> {
    let mut v = vec![];
    for root in codex_roots() {
        walk_jsonl(&root, &mut v, 0);
    }
    v
}

pub fn codex_stem_matches_id(path: &Path, id: &str) -> bool {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return false;
    }
    path.file_stem().and_then(|s| s.to_str()).is_some_and(|stem| {
        stem == id
            || stem.ends_with(&format!("-{id}"))
            || stem.ends_with(&format!("_{id}"))
    })
}

pub(crate) fn find_codex_file_in(sessions_dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    let mut candidates = vec![];
    walk_jsonl(sessions_dir, &mut candidates, 0);
    newest_matching_file(
        candidates
            .into_iter()
            .filter(|p| codex_stem_matches_id(p, id)),
    )
}

fn find_codex_file(id: &str) -> Option<PathBuf> {
    if let Some(p) = lookup_cached_path(ToolKind::Codex, id) {
        return Some(p);
    }
    let p = newest_matching_file(
        codex_files()
            .into_iter()
            .filter(|p| codex_stem_matches_id(p, id)),
    )?;
    remember_path(ToolKind::Codex, id, &p);
    Some(p)
}

fn scan_codex_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    scan_indexed_files(
        ToolKind::Codex,
        codex_files(),
        index,
        since_ms,
        scan_codex_fast,
    )
}

/// Newer rollouts use event_msg/item_completed, older ones event_msg/user_message
fn codex_user_text(p: &Value) -> Option<String> {
    let t = match p["type"].as_str()? {
        "user_message" => p["message"].as_str()?.to_string(),
        "item_completed" if p["item"]["type"] == "UserMessage" => p["item"]["content"]
            .as_array()?
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let t = t.trim();
    (!t.is_empty() && !t.starts_with('<')).then(|| t.to_string())
}

fn scan_codex_fast(p: &Path, mtime: i64, size: u64) -> Option<HistoryEntry> {
    let mut f = File::open(p).ok()?;
    let mut id = String::new();
    let mut cwd = String::new();
    let mut title: Option<String> = None;
    let mut count = 0u64;
    let mut last_ts = 0i64;
    let small = size <= SMALL_FILE_THRESHOLD;

    let mut bytes_read = 0u64;
    for line in BufReader::new(&f).lines().map_while(Result::ok) {
        bytes_read += line.len() as u64 + 1;
        if line.contains("session_meta") || line.contains("\"event_msg\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                    last_ts = last_ts.max(ts);
                }
                let pl = &v["payload"];
                match v["type"].as_str() {
                    Some("session_meta") => {
                        id = pl["id"].as_str().unwrap_or("").to_string();
                        cwd = pl["cwd"].as_str().unwrap_or("").to_string();
                    }
                    Some("event_msg") => {
                        if let Some(t) = codex_user_text(pl) {
                            count += 1;
                            title.get_or_insert(t);
                        } else if pl["type"] == "agent_message"
                            || (pl["type"] == "item_completed" && pl["item"]["type"] == "AgentMessage")
                        {
                            count += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        if !small {
            let have_head = !id.is_empty() && !cwd.is_empty() && title.is_some();
            let budget = if title.is_some() {
                HEAD_SCAN_BUDGET
            } else {
                HEAD_FALLBACK_BUDGET
            };
            if have_head || bytes_read >= budget {
                break;
            }
        }
    }

    if !small {
        let mut saw_tail_ts = false;
        for &win in TAIL_SCAN_WINDOWS {
            for line in read_tail_lines_window(&mut f, size, win) {
                if !line.contains("\"timestamp\"") {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
                        last_ts = last_ts.max(ts);
                        saw_tail_ts = true;
                    }
                }
            }
            if saw_tail_ts || size <= win {
                break;
            }
        }
        if !saw_tail_ts {
            last_ts = last_ts.max(mtime);
        }
    }

    if id.is_empty() || (count == 0 && title.is_none()) {
        return None;
    }
    Some(HistoryEntry {
        tool: ToolKind::Codex,
        id,
        cwd,
        title: truncate(&title.unwrap_or_default(), 100),
        updated_at: if last_ts > 0 { last_ts } else { mtime },
        message_count: small.then_some(count),
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: false,
    })
}

fn rollout_item_to_thread_item(item: &Value) -> Value {
    let t = item["type"].as_str().unwrap_or("");
    let mut out = json!({ "id": item["id"] });
    let camel = |s: &str| -> String {
        let mut c = s.chars();
        match c.next() {
            Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
            None => String::new(),
        }
    };
    out["type"] = json!(camel(t));
    match t {
        "AgentMessage" => {
            let text = item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
            out["text"] = json!(text);
        }
        "CommandExecution" => {
            out["command"] = item["command"].clone();
            out["cwd"] = item["cwd"].clone();
            out["status"] = json!(item["status"].as_str().map(|s| s.to_lowercase()).unwrap_or("completed".into()));
            out["aggregatedOutput"] = item["aggregated_output"].clone();
            out["exitCode"] = item["exit_code"].clone();
        }
        "FileChange" => {
            let changes: Vec<Value> = match &item["changes"] {
                Value::Array(a) => a.clone(),
                Value::Object(m) => m
                    .iter()
                    .map(|(path, c)| {
                        json!({"path": path, "diff": c["unified_diff"].as_str().or(c["diff"].as_str())})
                    })
                    .collect(),
                _ => vec![],
            };
            out["changes"] = json!(changes);
            out["status"] = json!("completed");
        }
        "Reasoning" => {
            out["summary"] = item["summary_text"].clone();
            out["content"] = item["raw_content"].clone();
        }
        _ => {}
    }
    out
}

fn read_codex_limited(p: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    let f = File::open(p)?;
    let mut out = vec![];
    let mut legacy = vec![];
    let mut saw_items = false;
    let mut truncated = false;
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if let Some(cap) = max_events {
            if (saw_items && out.len() >= cap) || (!saw_items && legacy.len() >= cap) {
                truncated = true;
                break;
            }
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["type"] != "event_msg" {
            continue;
        }
        let pl = &v["payload"];
        match pl["type"].as_str().unwrap_or("") {
            "item_completed" => {
                saw_items = true;
                let item = &pl["item"];
                if item["type"] == "UserMessage" {
                    if let Some(t) = codex_user_text(pl) {
                        out.push(EventBody::UserMessage { text: t, images: vec![], origin: None });
                    }
                    continue;
                }
                out.extend(codex::item_events(&rollout_item_to_thread_item(item), false));
            }
            "user_message" => {
                if let Some(t) = codex_user_text(pl) {
                    legacy.push(EventBody::UserMessage { text: t, images: vec![], origin: None });
                }
            }
            "agent_message" => {
                if let Some(t) = pl["message"].as_str() {
                    legacy.push(EventBody::AssistantText {
                        id: format!("legacy-{}", legacy.len()),
                        text: t.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    let mut res = if saw_items { out } else { legacy };
    if let Some(cap) = max_events {
        if res.len() > cap {
            res.truncate(cap);
            truncated = true;
        }
    }
    Ok((res, truncated))
}

// ---------------- Kiro ----------------

pub(crate) fn kiro_cli_dir() -> PathBuf {
    crate::paths::home().join(".kiro").join("sessions").join("cli")
}

#[derive(Deserialize)]
struct KiroMetaJson {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

fn kiro_json_files() -> Vec<PathBuf> {
    let dir = kiro_cli_dir();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json") && p.is_file())
        .collect()
}

fn scan_kiro_json(p: &Path, mtime: i64, _size: u64) -> Option<HistoryEntry> {
    let bytes = std::fs::read(p).ok()?;
    let meta: KiroMetaJson = serde_json::from_slice(&bytes).ok()?;
    let stem = p.file_stem()?.to_str()?.to_string();
    let id = meta
        .session_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(stem);
    let cwd = meta
        .cwd
        .unwrap_or_default()
        .trim_start_matches(r"\\?\")
        .to_string();
    let title_raw = meta.title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let log_path = p.with_extension("jsonl");
    let log_size = std::fs::metadata(&log_path).ok().map(|m| m.len());
    if title_raw.is_none() && log_size.unwrap_or(0) == 0 {
        return None;
    }
    let updated_at = meta
        .updated_at
        .as_deref()
        .and_then(parse_iso)
        .or_else(|| meta.created_at.as_deref().and_then(parse_iso))
        .unwrap_or(mtime);
    Some(HistoryEntry {
        tool: ToolKind::Kiro,
        id,
        cwd,
        title: truncate(&title_raw.unwrap_or_default(), 100),
        updated_at,
        message_count: None,
        readable: false,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: log_size,
        noise: false,
    })
}

fn scan_kiro_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    scan_indexed_files(
        ToolKind::Kiro,
        kiro_json_files(),
        index,
        since_ms,
        scan_kiro_json,
    )
}

async fn list_kiro(program: &Path) -> Result<Vec<HistoryEntry>> {
    let mut cmd: tokio::process::Command = crate::adapters::std_command(
        program,
        &[
            "chat".into(),
            "--list-sessions".into(),
            "--all-cwds".into(),
            "-f".into(),
            "json".into(),
        ],
    )
    .into();
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(20), cmd.output()).await??;
    let v: Value = serde_json::from_slice(&out.stdout)?;
    let mut res = vec![];
    for group in v.as_array().into_iter().flatten() {
        let cwd = group["cwd"]
            .as_str()
            .unwrap_or("")
            .trim_start_matches(r"\\?\")
            .to_string();
        for s in group["sessions"].as_array().into_iter().flatten() {
            res.push(HistoryEntry {
                tool: ToolKind::Kiro,
                id: s["sessionId"].as_str().unwrap_or("").to_string(),
                cwd: cwd.clone(),
                title: truncate(s["title"].as_str().unwrap_or(""), 100),
                updated_at: s["updatedAt"].as_str().and_then(parse_iso).unwrap_or(0),
                message_count: s["messageCount"].as_u64(),
                readable: false,
                imported_session_id: None,
                project_root: None,
                branch: None,
                file_size: None,
                noise: false,
            });
        }
    }
    Ok(res)
}

// ---------------- Cursor & ACP ----------------

async fn list_acp_singleflight(
    tool: ToolKind,
    account_key: &str,
    program: &Path,
    env_set: &std::collections::BTreeMap<String, String>,
    env_unset: &[String],
    explicit_auth: Option<&str>,
    store: Option<&Store>,
) -> Result<Vec<HistoryEntry>> {
    let map = ACP_INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (tool, account_key.to_string());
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
            let res = list_acp(tool, program, env_set, env_unset, explicit_auth).await;
            if let (Ok(entries), Some(s)) = (&res, store) {
                let _ = s.save_history_acp_cache(tool.as_str(), account_key, now_ms(), entries);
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

/// Start a short-lived `<tool> acp` to call session/list.
async fn list_acp(
    tool: ToolKind,
    program: &Path,
    env_set: &std::collections::BTreeMap<String, String>,
    env_unset: &[String],
    explicit_auth: Option<&str>,
) -> Result<Vec<HistoryEntry>> {
    let home = crate::paths::home();
    let mut p = crate::adapters::JsonProc::spawn_with_env(program, &["acp".into()], &home, env_set, env_unset)?;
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
                            tool,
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
                    let cursor = r["nextCursor"].as_str().map(str::to_string);
                    if cursor.is_none() || entries.len() > 500 {
                        break;
                    }
                    next_id += 1;
                    p.send(&json!({"jsonrpc":"2.0","id":next_id,"method":"session/list",
                        "params":{"cursor":cursor}}))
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
fn list_cursor_local() -> Vec<HistoryEntry> {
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

fn merge_cursor_acp_metadata(local: &mut Vec<HistoryEntry>, acp: &[HistoryEntry]) {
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

// ---------------- Subagent disk logs (Claude / Codex) ----------------

/// Parsed structured activity from a tool's on-disk subagent transcript (Claude `agent-*.jsonl`, Codex rollout).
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

fn subagent_source_label(p: &Path) -> Option<String> {
    let name = p.file_name()?.to_str()?;
    if let Some(parent) = p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()) {
        if parent == "subagents" || parent == "tasks" {
            return Some(format!("{parent}/{name}"));
        }
    }
    Some(name.to_string())
}

fn push_tail_event(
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

fn claude_subagent_candidates(task_id: &str) -> [String; 2] {
    if task_id.starts_with("agent-") {
        [format!("{task_id}.jsonl"), format!("agent-{task_id}.jsonl")]
    } else {
        [format!("agent-{task_id}.jsonl"), format!("{task_id}.jsonl")]
    }
}

fn find_claude_subagent_in_projects(projects_dir: &Path, external_id: Option<&str>, task_id: &str) -> Option<PathBuf> {
    if !projects_dir.is_dir() {
        return None;
    }
    let names = claude_subagent_candidates(task_id);
    // 1. Direct lookup under the parent session directory (`<projects>/<slug>/<external_id>/subagents/agent-<task_id>.jsonl`)
    if let Some(ext) = external_id.filter(|s| crate::adapters::is_valid_task_id(s)) {
        if let Ok(slugs) = std::fs::read_dir(projects_dir) {
            for slug in slugs.flatten() {
                let sub_dir = slug.path().join(ext).join("subagents");
                if sub_dir.is_dir() {
                    for name in &names {
                        let cand = sub_dir.join(name);
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
    }
    // 2. Fallback scan across `<projects>/<slug>/*/subagents/agent-<task_id>.jsonl`
    let mut matches = vec![];
    if let Ok(slugs) = std::fs::read_dir(projects_dir) {
        for slug in slugs.flatten() {
            if let Ok(entries) = std::fs::read_dir(slug.path()) {
                for entry in entries.flatten() {
                    let sub_dir = entry.path().join("subagents");
                    if sub_dir.is_dir() {
                        for name in &names {
                            let cand = sub_dir.join(name);
                            if cand.is_file() {
                                matches.push(cand);
                            }
                        }
                    }
                }
            }
        }
    }
    newest_matching_file(matches.into_iter())
}

/// Locate a Claude subagent transcript (`subagents/agent-<task_id>.jsonl`, falling back to a recorded `output_file`).
/// Checks the session's isolated `data_dir` (`CLAUDE_CONFIG_DIR`) before host defaults.
pub fn find_claude_subagent_file(
    data_dir: Option<&Path>,
    external_id: Option<&str>,
    task_id: &str,
    output_file: Option<&str>,
) -> Option<PathBuf> {
    if !crate::adapters::is_valid_task_id(task_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        if let Some(p) = find_claude_subagent_in_projects(&dir.join("projects"), external_id, task_id) {
            return Some(p);
        }
    }
    for root in claude_roots() {
        if let Some(p) = find_claude_subagent_in_projects(&root, external_id, task_id) {
            return Some(p);
        }
    }
    if let Some(out) = output_file.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(out);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn claude_subagent_user_text(v: &Value) -> Option<String> {
    if v["isMeta"].as_bool().unwrap_or(false) {
        return None;
    }
    let c = &v["message"]["content"];
    let text = if let Some(s) = c.as_str() {
        s.to_string()
    } else {
        c.as_array()?
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Parse a Claude subagent JSONL transcript (`agent-<id>.jsonl`, keeping `isSidechain: true` rows).
pub fn read_claude_subagent_log(p: &Path, max_events: usize) -> Result<SubagentDiskLog> {
    let f = File::open(p)?;
    let cap = max_events.clamp(1, 500);
    let mut buf = std::collections::VecDeque::with_capacity(cap.min(256));
    let mut seq = 0i64;
    let mut truncated = false;
    let mut block_n: HashMap<String, u32> = HashMap::new();
    let mut msg_usage: HashMap<String, (u64, u64, u64, u64)> = HashMap::new();
    let mut prompt: Option<String> = None;
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    let mut tool_uses = 0u64;
    let mut last_activity: Option<String> = None;
    let mut last_detail: Option<String> = None;
    let mut open_tools: Vec<(String, String, String)> = Vec::new();
    let mut fallback_ts = file_meta_pair(p).map(|(m, _)| m).unwrap_or_else(now_ms);

    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = v["timestamp"]
            .as_str()
            .and_then(parse_iso)
            .unwrap_or(fallback_ts);
        fallback_ts = ts;
        if started_at.is_none() {
            started_at = Some(ts);
        }
        ended_at = Some(ts);

        match v["type"].as_str() {
            Some("user") => {
                let mut had_tool_result = false;
                for ev in claude::user_content_events(&v["message"]["content"]) {
                    if let EventBody::ToolResult { id, .. } = &ev {
                        had_tool_result = true;
                        open_tools.retain(|(oid, _, _)| oid != id);
                        push_tail_event(&mut buf, &mut seq, ts, ev, cap, &mut truncated);
                    }
                }
                if !had_tool_result {
                    if let Some(t) = claude_subagent_user_text(&v) {
                        if prompt.is_none() {
                            prompt = Some(truncate(&t, 16 * 1024));
                        } else {
                            push_tail_event(
                                &mut buf,
                                &mut seq,
                                ts,
                                EventBody::UserMessage { text: t, images: vec![], origin: None },
                                cap,
                                &mut truncated,
                            );
                        }
                    }
                }
            }
            Some("assistant") => {
                let msg = &v["message"];
                let mid = msg["id"]
                    .as_str()
                    .or(v["uuid"].as_str())
                    .unwrap_or("")
                    .to_string();
                let u = &msg["usage"];
                if u.is_object() {
                    let key = if mid.is_empty() { format!("anon-{seq}") } else { mid.clone() };
                    let e = msg_usage.entry(key).or_insert((0, 0, 0, 0));
                    e.0 = e.0.max(u["input_tokens"].as_u64().unwrap_or(0));
                    e.1 = e.1.max(u["output_tokens"].as_u64().unwrap_or(0));
                    e.2 = e.2.max(u["cache_read_input_tokens"].as_u64().unwrap_or(0));
                    e.3 = e.3.max(u["cache_creation_input_tokens"].as_u64().unwrap_or(0));
                }
                for b in msg["content"].as_array().into_iter().flatten() {
                    let c = block_n.entry(mid.clone()).or_insert(0);
                    *c += 1;
                    for ev in claude::blocks_to_events(b, &format!("{mid}:{c}")) {
                        if let EventBody::ToolCall { id, name, title, .. } = &ev {
                            tool_uses += 1;
                            last_activity = Some(name.clone());
                            last_detail = (!title.is_empty()).then(|| truncate(title, 120));
                            open_tools.push((id.clone(), name.clone(), title.clone()));
                        }
                        push_tail_event(&mut buf, &mut seq, ts, ev, cap, &mut truncated);
                    }
                }
            }
            _ => {}
        }
    }

    let (activity, activity_detail) = if let Some((_, name, title)) = open_tools.last() {
        (Some(name.clone()), (!title.is_empty()).then(|| truncate(title, 120)))
    } else {
        (last_activity, last_detail)
    };
    let tokens_sum: u64 = msg_usage
        .values()
        .map(|(i, o, cr, cw)| i.saturating_add(*o).saturating_add(*cr).saturating_add(*cw))
        .sum();
    Ok(SubagentDiskLog {
        events: buf.into_iter().collect(),
        prompt,
        started_at,
        ended_at,
        tool_uses,
        total_tokens: (tokens_sum > 0).then_some(tokens_sum),
        activity,
        activity_detail,
        truncated,
        source: subagent_source_label(p),
    })
}

/// Locate a Codex subagent rollout file by its thread ID, preferring the session's isolated `CODEX_HOME`.
pub fn find_codex_subagent_file(data_dir: Option<&Path>, task_id: &str) -> Option<PathBuf> {
    if !crate::adapters::is_valid_task_id(task_id) {
        return None;
    }
    if let Some(dir) = data_dir {
        if let Some(p) = find_codex_file_in(&dir.join("sessions"), task_id) {
            return Some(p);
        }
    }
    find_codex_file(task_id)
}

/// Parse a Codex subagent rollout JSONL into structured events (bounded tail window).
/// Separates modern `item_completed` events from legacy `response_item`/`agent_reasoning`/`agent_message`
/// fallback events so mixed rollouts never emit duplicates or double-count `tool_uses`.
pub fn read_codex_subagent_log(p: &Path, max_events: usize) -> Result<SubagentDiskLog> {
    let f = File::open(p)?;
    let cap = max_events.clamp(1, 500);
    // Primary buffer: modern Codex `event_msg/item_completed` entries
    let mut primary_buf = std::collections::VecDeque::with_capacity(cap.min(256));
    let mut primary_seq = 0i64;
    let mut primary_truncated = false;
    let mut primary_tool_uses = 0u64;
    let mut primary_activity: Option<String> = None;
    let mut primary_detail: Option<String> = None;
    // Fallback buffer: legacy `response_item` + `agent_reasoning` + `agent_message` entries
    let mut fb_buf = std::collections::VecDeque::with_capacity(cap.min(256));
    let mut fb_seq = 0i64;
    let mut fb_truncated = false;
    let mut fb_tool_uses = 0u64;
    let mut fb_activity: Option<String> = None;
    let mut fb_detail: Option<String> = None;

    let mut prompt: Option<String> = None;
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    let mut total_tokens: Option<u64> = None;
    let mut fallback_ts = file_meta_pair(p).map(|(m, _)| m).unwrap_or_else(now_ms);
    let mut saw_items = false;

    for line in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let ts = v["timestamp"]
            .as_str()
            .and_then(parse_iso)
            .unwrap_or(fallback_ts);
        fallback_ts = ts;
        if started_at.is_none() {
            started_at = Some(ts);
        }
        ended_at = Some(ts);
        let line_type = v["type"].as_str().unwrap_or("");
        let pl = &v["payload"];
        if line_type == "response_item" {
            match pl["type"].as_str().unwrap_or("") {
                "function_call" | "custom_tool_call" => {
                    let call_id = pl["call_id"]
                        .as_str()
                        .or(pl["id"].as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = pl["name"].as_str().unwrap_or("tool").to_string();
                    let raw_args = pl["arguments"].as_str().or(pl["input"].as_str()).unwrap_or("");
                    let input: Value = serde_json::from_str(raw_args)
                        .unwrap_or_else(|_| Value::String(raw_args.to_string()));
                    let title = input["command"]
                        .as_str()
                        .or_else(|| input["cmd"].as_str())
                        .or_else(|| input["path"].as_str())
                        .or_else(|| input["file_path"].as_str())
                        .unwrap_or("")
                        .to_string();
                    fb_tool_uses += 1;
                    fb_activity = Some(name.clone());
                    fb_detail = (!title.is_empty()).then(|| truncate(&title, 120));
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::ToolCall { id: call_id, name, title, input, diffs: vec![] },
                        cap,
                        &mut fb_truncated,
                    );
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let call_id = pl["call_id"].as_str().unwrap_or("").to_string();
                    let output = pl["output"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| pl["output"].to_string());
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::ToolResult { id: call_id, output: truncate(&output, 64 * 1024), is_error: false },
                        cap,
                        &mut fb_truncated,
                    );
                }
                _ => {}
            }
            continue;
        }
        if line_type != "event_msg" {
            continue;
        }
        match pl["type"].as_str().unwrap_or("") {
            "item_completed" => {
                saw_items = true;
                let item = &pl["item"];
                if item["type"] == "UserMessage" {
                    if let Some(t) = codex_user_text(pl) {
                        if prompt.is_none() {
                            prompt = Some(truncate(&t, 16 * 1024));
                        } else {
                            push_tail_event(
                                &mut primary_buf,
                                &mut primary_seq,
                                ts,
                                EventBody::UserMessage { text: t, images: vec![], origin: None },
                                cap,
                                &mut primary_truncated,
                            );
                        }
                    }
                    continue;
                }
                for ev in codex::item_events(&rollout_item_to_thread_item(item), false) {
                    if let EventBody::ToolCall { name, title, .. } = &ev {
                        primary_tool_uses += 1;
                        primary_activity = Some(name.clone());
                        primary_detail = (!title.is_empty()).then(|| truncate(title, 120));
                    }
                    push_tail_event(&mut primary_buf, &mut primary_seq, ts, ev, cap, &mut primary_truncated);
                }
            }
            "user_message" => {
                if let Some(t) = codex_user_text(pl) {
                    if prompt.is_none() {
                        prompt = Some(truncate(&t, 16 * 1024));
                    }
                }
            }
            "agent_reasoning" => {
                if let Some(t) = pl["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let id = format!("r-{fb_seq}");
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::Thinking { id, text: t.to_string() },
                        cap,
                        &mut fb_truncated,
                    );
                }
            }
            "agent_message" => {
                if let Some(t) = pl["message"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let id = format!("m-{fb_seq}");
                    push_tail_event(
                        &mut fb_buf,
                        &mut fb_seq,
                        ts,
                        EventBody::AssistantText { id, text: t.to_string() },
                        cap,
                        &mut fb_truncated,
                    );
                }
            }
            "token_count" => {
                let tu = &pl["info"]["total_token_usage"];
                let tot = tu["total_tokens"].as_u64().unwrap_or_else(|| {
                    tu["input_tokens"].as_u64().unwrap_or(0)
                        + tu["output_tokens"].as_u64().unwrap_or(0)
                });
                if tot > 0 {
                    total_tokens = Some(total_tokens.unwrap_or(0).max(tot));
                }
            }
            _ => {}
        }
    }

    let (events, tool_uses, activity, activity_detail, truncated) = if saw_items {
        (
            primary_buf.into_iter().collect(),
            primary_tool_uses,
            primary_activity,
            primary_detail,
            primary_truncated,
        )
    } else {
        (
            fb_buf.into_iter().collect(),
            fb_tool_uses,
            fb_activity,
            fb_detail,
            fb_truncated,
        )
    };

    Ok(SubagentDiskLog {
        events,
        prompt,
        started_at,
        ended_at,
        tool_uses,
        total_tokens,
        activity,
        activity_detail,
        truncated,
        source: subagent_source_label(p),
    })
}

// ---------------- Pi local tree-JSONL history ----------------

pub(crate) fn pi_sessions_root() -> PathBuf {
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_SESSION_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir).join("sessions");
        }
    }
    crate::paths::home().join(".pi").join("agent").join("sessions")
}

fn collect_pi_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(p);
        } else if p.is_dir() {
            if let Ok(sub) = std::fs::read_dir(&p) {
                for s in sub.flatten() {
                    let sp = s.path();
                    if sp.is_file() && sp.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        out.push(sp);
                    }
                }
            }
        }
    }
    out
}

fn find_pi_file(id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    if let Some(p) = lookup_cached_path(ToolKind::Pi, id) {
        return Some(p);
    }
    let suffix = format!("_{id}.jsonl");
    let exact = format!("{id}.jsonl");
    for p in collect_pi_files(&pi_sessions_root()) {
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if fname == exact || fname.ends_with(&suffix) {
            remember_path(ToolKind::Pi, id, &p);
            return Some(p);
        }
    }
    None
}

fn scan_pi_indexed(
    index: HashMap<String, CachedHistoryRow>,
    since_ms: Option<i64>,
) -> (Vec<(HistoryEntry, PathBuf)>, Vec<CachedHistoryRow>, Vec<String>, bool) {
    let files = collect_pi_files(&pi_sessions_root());
    scan_indexed_files(ToolKind::Pi, files, index, since_ms, scan_pi_file)
}

fn pi_user_text(msg: &Value) -> String {
    let content = &msg["content"];
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| (b["type"].as_str() == Some("text")).then(|| b["text"].as_str()).flatten())
        .collect::<Vec<_>>()
        .join("\n")
}

fn scan_pi_file(path: &Path, mtime_ms: i64, size: u64) -> Option<HistoryEntry> {
    let f = File::open(path).ok()?;
    let reader = BufReader::new(f);
    let mut id = String::new();
    let mut cwd = String::new();
    let mut updated_at = mtime_ms;
    let mut custom_name = String::new();
    let mut first_user = String::new();
    let mut msg_count = 0u32;

    for (idx, line) in reader.lines().enumerate() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(ts) = v["timestamp"].as_str().and_then(parse_iso) {
            updated_at = updated_at.max(ts);
        }
        match v["type"].as_str().unwrap_or("") {
            "session" if idx == 0 || id.is_empty() => {
                if let Some(s) = v["id"].as_str() {
                    id = s.to_string();
                }
                if let Some(c) = v["cwd"].as_str() {
                    cwd = c.to_string();
                }
            }
            "session_info" => {
                if let Some(n) = v["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    custom_name = n.to_string();
                }
            }
            "message" => {
                let msg = &v["message"];
                if msg["role"].as_str() == Some("user") {
                    msg_count = msg_count.saturating_add(1);
                    if first_user.is_empty() {
                        let txt = pi_user_text(msg);
                        let clean = txt.trim();
                        if !clean.is_empty() {
                            first_user = truncate(clean.lines().next().unwrap_or(clean), 120);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if id.is_empty() {
        return None;
    }
    let title = if !custom_name.is_empty() {
        custom_name
    } else {
        first_user
    };
    Some(HistoryEntry {
        tool: ToolKind::Pi,
        id,
        cwd,
        title,
        updated_at,
        message_count: Some(msg_count as u64),
        readable: true,
        imported_session_id: None,
        project_root: None,
        branch: None,
        file_size: Some(size),
        noise: msg_count == 0,
    })
}

fn read_pi_limited(path: &Path, max_events: Option<usize>) -> Result<(Vec<EventBody>, bool)> {
    let text = std::fs::read_to_string(path)?;
    let mut entries: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut last_tree_idx: Option<usize> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if v["type"].as_str() == Some("session") {
            continue;
        }
        let idx = entries.len();
        if let Some(eid) = v["id"].as_str().filter(|s| !s.is_empty()) {
            by_id.insert(eid.to_string(), idx);
            last_tree_idx = Some(idx);
        }
        entries.push(v);
    }

    // Trace active branch from the latest leaf entry back to root; fall back to linear order for v1 files.
    let ordered: Vec<&Value> = if let Some(mut cur_idx) = last_tree_idx {
        let mut chain = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while seen.insert(cur_idx) {
            let entry = &entries[cur_idx];
            chain.push(entry);
            let Some(pid) = entry["parentId"].as_str().filter(|s| !s.is_empty()) else {
                break;
            };
            let Some(&pidx) = by_id.get(pid) else {
                break;
            };
            cur_idx = pidx;
        }
        chain.reverse();
        chain
    } else {
        entries.iter().collect()
    };

    let mut evs: Vec<EventBody> = Vec::new();
    let mut call_idx: HashMap<String, usize> = HashMap::new();
    let mut seg_n = 0u64;

    for entry in ordered {
        match entry["type"].as_str().unwrap_or("") {
            "message" => {
                let msg = &entry["message"];
                match msg["role"].as_str().unwrap_or("") {
                    "user" => {
                        let txt = pi_user_text(msg);
                        if !txt.trim().is_empty() {
                            evs.push(EventBody::UserMessage {
                                text: txt,
                                images: vec![],
                                origin: None,
                            });
                        }
                    }
                    "assistant" => {
                        for block in msg["content"].as_array().into_iter().flatten() {
                            match block["type"].as_str().unwrap_or("") {
                                "thinking" => {
                                    if let Some(t) = block["thinking"].as_str().filter(|s| !s.trim().is_empty()) {
                                        seg_n += 1;
                                        evs.push(EventBody::Thinking {
                                            id: format!("pi-h-{seg_n}"),
                                            text: t.to_string(),
                                        });
                                    }
                                }
                                "text" => {
                                    if let Some(t) = block["text"].as_str().filter(|s| !s.trim().is_empty()) {
                                        seg_n += 1;
                                        evs.push(EventBody::AssistantText {
                                            id: format!("pi-h-{seg_n}"),
                                            text: t.to_string(),
                                        });
                                    }
                                }
                                "toolCall" => {
                                    let cid = block["id"].as_str().unwrap_or("").to_string();
                                    let name = block["name"].as_str().unwrap_or("tool").to_string();
                                    let input = block["arguments"].clone();
                                    let title = input["command"]
                                        .as_str()
                                        .or_else(|| input["path"].as_str())
                                        .unwrap_or(&name)
                                        .to_string();
                                    if !cid.is_empty() {
                                        call_idx.insert(cid.clone(), evs.len());
                                    }
                                    evs.push(EventBody::ToolCall {
                                        id: cid,
                                        name,
                                        title,
                                        input,
                                        diffs: vec![],
                                    });
                                }
                                _ => {}
                            }
                        }
                        if let Some(usage) = crate::adapters::pi::parse_usage(&msg["usage"]) {
                            evs.push(EventBody::Usage { usage });
                        }
                    }
                    "toolResult" => {
                        let cid = msg["toolCallId"].as_str().unwrap_or("").to_string();
                        let output = crate::adapters::pi::extract_content_text(&msg["content"]);
                        let is_error = msg["isError"].as_bool().unwrap_or(false);
                        if let Some(diff) = msg["details"]["diff"].as_str().filter(|d| !d.is_empty()) {
                            if let Some(&idx) = call_idx.get(&cid) {
                                if let Some(EventBody::ToolCall { input, diffs, .. }) = evs.get_mut(idx) {
                                    let path = input["path"]
                                        .as_str()
                                        .or_else(|| input["file_path"].as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    diffs.push(FileDiff {
                                        path,
                                        old_text: None,
                                        new_text: None,
                                        unified: Some(diff.to_string()),
                                    });
                                }
                            }
                        }
                        evs.push(EventBody::ToolResult {
                            id: cid,
                            output: truncate(&output, 64 * 1024),
                            is_error,
                        });
                    }
                    _ => {}
                }
            }
            "compaction" => {
                evs.push(EventBody::Compact {
                    phase: "done".into(),
                    trigger: Some("auto".into()),
                    pre_tokens: entry["tokensBefore"].as_u64(),
                    post_tokens: None,
                    duration_ms: None,
                });
            }
            _ => {}
        }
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

// ---------------- OpenCode read-only SQLite history (`opencode.db`) ----------------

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

fn list_opencode_db(db_path: &Path, since_ms: Option<i64>) -> Vec<HistoryEntry> {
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

fn read_opencode_db_limited(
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
    use std::io::Write;

    #[test]
    fn session_file_rejects_paths() {
        for id in ["", "../x", "a/b", "a\\b", ".."] {
            assert!(session_file(ToolKind::Kiro, id).is_none(), "{id}");
        }
        assert!(session_file(ToolKind::Cursor, "abc").is_none());
    }

    #[test]
    fn claude_file_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("abc.jsonl");
        let mut f = File::create(&p).unwrap();
        writeln!(f, r#"{{"type":"user","isMeta":true,"message":{{"role":"user","content":"<x>"}},"cwd":"/w","timestamp":"2026-01-01T00:00:00Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"role":"user","content":"fix a bug"}},"cwd":"/w","timestamp":"2026-01-01T00:00:01Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"assistant","message":{{"id":"m1","content":[{{"type":"text","text":"ok"}},{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"ls"}}}}]}},"cwd":"/w","timestamp":"2026-01-01T00:00:02Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":"a.txt"}}]}},"cwd":"/w","timestamp":"2026-01-01T00:00:03Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"ai-title","aiTitle":"Fix issue"}}"#).unwrap();
        drop(f);
        let e = scan_claude(&p, 0).unwrap();
        assert_eq!(e.title, "Fix issue");
        assert_eq!(e.cwd, "/w");
        let (evs, truncated) = read_claude_limited(&p, None).unwrap();
        assert!(!truncated);
        assert!(matches!(&evs[0], EventBody::UserMessage { text, .. } if text == "fix a bug"));
        assert!(matches!(&evs[1], EventBody::AssistantText { .. }));
        assert!(matches!(&evs[2], EventBody::ToolCall { name, .. } if name == "Bash"));
        assert!(matches!(&evs[3], EventBody::ToolResult { output, .. } if output == "a.txt"));

        let (capped, was_trunc) = read_claude_limited(&p, Some(2)).unwrap();
        assert!(was_trunc);
        assert_eq!(capped.len(), 2);
    }

    #[test]
    fn large_codex_head_tail_scan_reads_first_user_past_128k_and_tail_ts() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rollout-large.jsonl");
        let mut f = File::create(&p).unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-05-01T00:00:00Z","type":"session_meta","payload":{{"id":"codex-big-1","cwd":"/repo/app"}}}}"#
        )
        .unwrap();
        // Pad >150 KiB before the first real user message
        let pad = "x".repeat(16_000);
        for _ in 0..10 {
            writeln!(
                f,
                r#"{{"timestamp":"2026-05-01T00:00:01Z","type":"response_item","payload":{{"blob":"{pad}"}}}}"#
            )
            .unwrap();
        }
        writeln!(
            f,
            r#"{{"timestamp":"2026-05-01T00:01:00Z","type":"event_msg","payload":{{"type":"user_message","message":"Optimize history import speed"}}}}"#
        )
        .unwrap();
        // Pad another >400 KiB of tool outputs
        for _ in 0..28 {
            writeln!(
                f,
                r#"{{"timestamp":"2026-05-01T00:02:00Z","type":"response_item","payload":{{"blob":"{pad}"}}}}"#
            )
            .unwrap();
        }
        writeln!(
            f,
            r#"{{"timestamp":"2026-05-02T12:30:00Z","type":"event_msg","payload":{{"type":"agent_message","message":"done"}}}}"#
        )
        .unwrap();
        drop(f);
        let sz = std::fs::metadata(&p).unwrap().len();
        assert!(sz > SMALL_FILE_THRESHOLD);
        let e = scan_codex_fast(&p, 0, sz).unwrap();
        assert_eq!(e.id, "codex-big-1");
        assert_eq!(e.cwd, "/repo/app");
        assert_eq!(e.title, "Optimize history import speed");
        assert_eq!(e.updated_at, parse_iso("2026-05-02T12:30:00Z").unwrap());
        assert_eq!(e.message_count, None);
        assert_eq!(e.file_size, Some(sz));
    }

    #[test]
    fn kiro_json_direct_scan_skips_empty_and_strips_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let valid_json = dir.path().join("kiro-1.json");
        let valid_log = dir.path().join("kiro-1.jsonl");
        std::fs::write(
            &valid_json,
            r#"{"session_id":"kiro-1","cwd":"\\\\?\\D:\\code\\proj","title":"Investigate issue","updated_at":"2026-11-01T10:00:00Z","session_state":{"huge":[1,2,3]}}"#,
        )
        .unwrap();
        std::fs::write(&valid_log, "line\n").unwrap();
        let e = scan_kiro_json(&valid_json, 0, 0).unwrap();
        assert_eq!(e.id, "kiro-1");
        assert_eq!(e.cwd, r"D:\code\proj");
        assert_eq!(e.title, "Investigate issue");
        assert_eq!(e.file_size, Some(5));

        let empty_json = dir.path().join("kiro-empty.json");
        std::fs::write(
            &empty_json,
            r#"{"session_id":"kiro-empty","cwd":"/tmp/probe","title":null,"updated_at":"2026-11-01T10:00:00Z"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("kiro-empty.jsonl"), "").unwrap();
        assert!(scan_kiro_json(&empty_json, 0, 0).is_none());
    }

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
    fn dedup_keeps_newer_copy_and_matches_exact_codex_id_in_target_dir() {
        let dir = tempfile::tempdir().unwrap();
        let older_p = dir.path().join("host/rollout-2026-11-01-tid-1.jsonl");
        let newer_p = dir.path().join("acct/rollout-2026-11-02-tid-1.jsonl");
        let decoy_p = dir.path().join("acct/rollout-2026-11-02-tid-100.jsonl");
        std::fs::create_dir_all(older_p.parent().unwrap()).unwrap();
        std::fs::create_dir_all(newer_p.parent().unwrap()).unwrap();
        std::fs::write(&older_p, "{}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&newer_p, "{}\n").unwrap();
        std::fs::write(&decoy_p, "{}\n").unwrap();

        let mk = |updated_at: i64, title: &str| HistoryEntry {
            tool: ToolKind::Codex,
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

        let iso_empty = tempfile::tempdir().unwrap();
        assert!(!tool_session_exists_in(ToolKind::Codex, "tid-1", Some(iso_empty.path())));
        let acct_sessions = dir.path().join("acct");
        assert!(find_codex_file_in(&acct_sessions, "tid-1").as_ref() == Some(&newer_p));
        assert!(!codex_stem_matches_id(&decoy_p, "tid-1"));
        assert!(!codex_stem_matches_id(&decoy_p, "tid"));
    }

    #[test]
    fn progressive_tail_scan_handles_oversized_last_line_and_mtime_fallback() {
        let dir = tempfile::tempdir().unwrap();
        // Case A: last line is ~90 KiB (exceeds 64 KiB first window, fits in 256 KiB second window)
        let p_mid = dir.path().join("tail-90k.jsonl");
        let mut f_mid = File::create(&p_mid).unwrap();
        writeln!(
            f_mid,
            r#"{{"type":"user","cwd":"/repo/a","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"head msg"}}}}"#
        )
        .unwrap();
        let pad_20k = "p".repeat(20_000);
        for _ in 0..15 {
            writeln!(
                f_mid,
                r#"{{"type":"assistant","timestamp":"2026-01-01T00:01:00Z","message":{{"id":"m","content":[{{"type":"text","text":"{pad_20k}"}}]}}}}"#
            )
            .unwrap();
        }
        let big_tail_pad = "z".repeat(90_000);
        writeln!(
            f_mid,
            r#"{{"type":"assistant","timestamp":"2026-05-10T08:00:00Z","message":{{"id":"m_last","content":[{{"type":"text","text":"{big_tail_pad}"}}]}}}}"#
        )
        .unwrap();
        drop(f_mid);
        let sz_mid = std::fs::metadata(&p_mid).unwrap().len();
        let e_mid = scan_claude_fast(&p_mid, 100, sz_mid).unwrap();
        assert_eq!(e_mid.updated_at, parse_iso("2026-05-10T08:00:00Z").unwrap());

        // Case B: last line exceeds max 1 MiB tail window -> falls back to mtime instead of stale head timestamp
        let p_huge = dir.path().join("tail-1200k.jsonl");
        let mut f_huge = File::create(&p_huge).unwrap();
        writeln!(
            f_huge,
            r#"{{"type":"user","cwd":"/repo/b","timestamp":"2026-01-01T00:00:00Z","message":{{"role":"user","content":"old head"}}}}"#
        )
        .unwrap();
        let huge_tail = "h".repeat(1_200_000);
        writeln!(
            f_huge,
            r#"{{"type":"assistant","timestamp":"2026-05-15T09:00:00Z","message":{{"id":"m_huge","content":[{{"type":"text","text":"{huge_tail}"}}]}}}}"#
        )
        .unwrap();
        drop(f_huge);
        let sz_huge = std::fs::metadata(&p_huge).unwrap().len();
        let mtime = parse_iso("2026-05-20T00:00:00Z").unwrap();
        let e_huge = scan_claude_fast(&p_huge, mtime, sz_huge).unwrap();
        assert_eq!(e_huge.updated_at, mtime);
    }

    #[tokio::test]
    async fn acp_inflight_watch_shares_fresh_result_with_concurrent_waiters() {
        let key = (ToolKind::Antigravity, format!("test-{}", uuid::Uuid::new_v4()));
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
            tool: ToolKind::Antigravity,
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

#[cfg(test)]
mod codebuddy_tests {
    #[test]
    fn scan() {
        let d = std::env::temp_dir().join(format!("ah-cb-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("s1.jsonl");
        std::fs::write(&p, concat!(
            r#"{"id":"a","timestamp":1,"type":"message","role":"user","content":[{"type":"input_text","text":"<command-name>/clear</command-name>"}],"providerData":{"skipRun":true},"sessionId":"s1","cwd":"d:\\x"}"#, "\n",
            r#"{"id":"b","timestamp":5,"type":"message","role":"user","content":[{"type":"input_text","text":"Write a command for me"}],"sessionId":"s1","cwd":"d:\\x"}"#, "\n",
            r#"{"id":"c","timestamp":9,"type":"message","role":"assistant","content":[{"type":"output_text","text":"Sure"}],"sessionId":"s1","cwd":"d:\\x"}"#, "\n",
        )).unwrap();
        let e = super::scan_codebuddy(&p, 0).unwrap();
        assert_eq!((e.id.as_str(), e.cwd.as_str(), e.title.as_str(), e.message_count, e.updated_at), ("s1", "d:\\x", "Write a command for me", Some(2), 9));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn claude_subagent_file_discovery_and_read() {
        let base = std::env::temp_dir().join(format!("yi-sub-claude-{}", uuid::Uuid::new_v4()));
        let sub_dir = base.join("projects").join("demo-proj").join("ext-1").join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let f = sub_dir.join("agent-a90b123.jsonl");
        std::fs::write(
            &f,
            concat!(
                r#"{"type":"user","isSidechain":true,"timestamp":"2026-12-08T01:00:00Z","message":{"role":"user","content":"Audit the 3D exporter"}}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-08T01:00:05Z","message":{"id":"m1","usage":{"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":300,"cache_creation_input_tokens":0},"content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"pytest tests/test_3d.py"}}]}}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-08T01:00:06Z","message":{"id":"m1","usage":{"input_tokens":1000,"output_tokens":250,"cache_read_input_tokens":300,"cache_creation_input_tokens":0},"content":[{"type":"text","text":"Running tests now."}]}}"#, "\n",
                r#"{"type":"user","isSidechain":true,"timestamp":"2026-12-08T01:00:10Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"2 passed"}]}}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-08T01:00:12Z","message":{"id":"m2","usage":{"input_tokens":500,"output_tokens":100},"content":[{"type":"tool_use","id":"tu2","name":"Read","input":{"file_path":"src/export.py"}}]}}"#, "\n",
            ),
        )
        .unwrap();

        assert!(super::find_claude_subagent_file(Some(&base), Some("ext-1"), "../evil", None).is_none());
        let found = super::find_claude_subagent_file(Some(&base), Some("ext-1"), "a90b123", None);
        assert_eq!(found.as_deref(), Some(f.as_path()));

        let log = super::read_claude_subagent_log(&f, 50).unwrap();
        assert_eq!(log.prompt.as_deref(), Some("Audit the 3D exporter"));
        assert_eq!(log.tool_uses, 2);
        // m1 deduplicated: 1000+250+300 = 1550; m2: 500+100 = 600; total = 2150
        assert_eq!(log.total_tokens, Some(2150));
        assert_eq!(log.activity.as_deref(), Some("Read"));
        assert_eq!(log.activity_detail.as_deref(), Some("src/export.py"));
        assert!(!log.truncated);
        assert_eq!(log.events.len(), 4);

        let capped = super::read_claude_subagent_log(&f, 2).unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.events.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn codex_subagent_file_discovery_and_read() {
        let base = std::env::temp_dir().join(format!("yi-sub-codex-{}", uuid::Uuid::new_v4()));
        let day_dir = base.join("sessions").join("2026").join("12").join("08");
        std::fs::create_dir_all(&day_dir).unwrap();
        let f = day_dir.join("rollout-2026-12-08T01-00-00-sub-thread-99.jsonl");
        std::fs::write(
            &f,
            concat!(
                r#"{"timestamp":"2026-12-08T01:00:00Z","type":"session_meta","payload":{"id":"sub-thread-99","cwd":"/repo"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:02Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"Checking parser"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:04Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"shell_command","arguments":"{\"command\":\"cargo test\"}"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:09Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:10Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":4200}}}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:00:11Z","type":"event_msg","payload":{"type":"agent_message","message":"All checks passed."}}"#, "\n",
            ),
        )
        .unwrap();

        let found = super::find_codex_subagent_file(Some(&base), "sub-thread-99");
        assert_eq!(found.as_deref(), Some(f.as_path()));

        let log = super::read_codex_subagent_log(&f, 50).unwrap();
        assert_eq!(log.prompt, None);
        assert_eq!(log.tool_uses, 1);
        assert_eq!(log.total_tokens, Some(4200));
        assert_eq!(log.activity.as_deref(), Some("shell_command"));
        assert!(!log.truncated);
        assert!(log.events.len() >= 4);

        // Mixed rollout with BOTH legacy response_item/agent_reasoning/agent_message AND modern item_completed
        // must prefer item_completed exclusively without duplicating events or doubling tool_uses.
        let mixed = day_dir.join("rollout-2026-12-08T01-05-00-sub-mixed-1.jsonl");
        std::fs::write(
            &mixed,
            concat!(
                r#"{"timestamp":"2026-12-08T01:05:00Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"Thinking before call"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:01Z","type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"shell_command","arguments":"{\"command\":\"cargo test\"}"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:02Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:02Z","type":"event_msg","payload":{"type":"agent_message","message":"Earlier duplicate"}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:03Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"c1","command":"cargo test","status":"completed","aggregated_output":"ok","exit_code":0}}}"#, "\n",
                r#"{"timestamp":"2026-12-08T01:05:04Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"m1","content":[{"type":"Text","text":"Final verified reply."}]}}}"#, "\n",
            ),
        )
        .unwrap();
        let mlog = super::read_codex_subagent_log(&mixed, 50).unwrap();
        assert_eq!(mlog.tool_uses, 1);
        assert_eq!(
            mlog.events.iter().filter(|e| matches!(e.body, super::EventBody::ToolCall { .. })).count(),
            1
        );
        assert_eq!(
            mlog.events.iter().filter(|e| matches!(e.body, super::EventBody::AssistantText { .. })).count(),
            1
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pi_tree_history_scan_and_read() {
        let dir = std::env::temp_dir().join(format!("yi-pi-hist-{}", uuid::Uuid::new_v4()));
        let sub = dir.join("--tmp-repo--");
        std::fs::create_dir_all(&sub).unwrap();
        let path = sub.join("2026-12-11T07-00-00-000Z_pi-sess-1.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":3,"id":"pi-sess-1","timestamp":"2026-12-11T07:00:00.000Z","cwd":"/tmp/repo"}"#, "\n",
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-11T07:00:01.000Z","message":{"role":"user","content":"Fix bug","timestamp":1796972401000}}"#, "\n",
                r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-11T07:00:02.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspecting"},{"type":"toolCall","id":"tc1","name":"edit","arguments":{"path":"a.rs"}}],"provider":"openai","model":"gpt-6.2-sol","usage":{"input":100,"output":20,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.001}},"stopReason":"toolUse","timestamp":1796972402000}}"#, "\n",
                r#"{"type":"message","id":"m_abandoned","parentId":"m1","timestamp":"2026-12-11T07:00:02.500Z","message":{"role":"assistant","content":[{"type":"text","text":"Abandoned branch"}],"provider":"openai","model":"gpt-6.2-sol","stopReason":"stop","timestamp":1796972402500}}"#, "\n",
                r#"{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-11T07:00:03.000Z","message":{"role":"toolResult","toolCallId":"tc1","toolName":"edit","content":[{"type":"text","text":"ok"}],"details":{"diff":"--- a.rs\n+++ a.rs\n@@ -1 +1 @@\n-a\n+b\n"},"isError":false,"timestamp":1796972403000}}"#, "\n",
                r#"{"type":"message","id":"m4","parentId":"m3","timestamp":"2026-12-11T07:00:04.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Fixed!"}],"provider":"openai","model":"gpt-6.2-sol","stopReason":"stop","timestamp":1796972404000}}"#, "\n",
                r#"{"type":"session_info","id":"s1","parentId":"m4","timestamp":"2026-12-11T07:00:05.000Z","name":"Bug fix session"}"#, "\n",
            ),
        )
        .unwrap();

        let entry = super::scan_pi_file(&path, 1796972405000, 1000).unwrap();
        assert_eq!(entry.id, "pi-sess-1");
        assert_eq!(entry.cwd, "/tmp/repo");
        assert_eq!(entry.title, "Bug fix session");
        assert_eq!(entry.message_count, Some(1));

        let (evs, truncated) = super::read_pi_limited(&path, None).unwrap();
        assert!(!truncated);
        assert!(!evs.iter().any(|e| matches!(e, super::EventBody::AssistantText { text, .. } if text == "Abandoned branch")));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::UserMessage { text, .. } if text == "Fix bug")));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::Thinking { text, .. } if text == "Inspecting")));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::ToolCall { id, diffs, .. } if id == "tc1" && !diffs.is_empty())));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::ToolResult { id, is_error: false, .. } if id == "tc1")));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::AssistantText { text, .. } if text == "Fixed!")));

        let _ = std::fs::remove_dir_all(&dir);
    }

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

        let entries = super::list_opencode_db(&db, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "ses_1");
        assert_eq!(entries[0].title, "Echo test");
        assert_eq!(entries[0].message_count, Some(1));

        let (evs, truncated) = super::read_opencode_db_limited(&db, "ses_1", None).unwrap();
        assert!(!truncated);
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::UserMessage { text, .. } if text == "Run echo hi")));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::ToolCall { id, name, .. } if id == "call_1" && name == "shell")));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::ToolResult { id, output, is_error: false } if id == "call_1" && output.contains("hi"))));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::ToolResult { id, output, is_error: true } if id == "call_2" && output.contains("boom\nexit code: 2"))));
        assert!(evs.iter().any(|e| matches!(e, super::EventBody::AssistantText { text, .. } if text == "DONE")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
