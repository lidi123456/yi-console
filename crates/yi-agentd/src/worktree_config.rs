//! Repository-checked-in worktree environment config (`.yi/worktree.yaml` + `.worktreeinclude`),
//! SHA-256 hook trust registry, safe hook execution, and managed worktree disk-usage scanner.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use yi_proto::{error_codes, AppError, SessionInfo};

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_INCLUDE_FILE_BYTES: u64 = 32 * 1024 * 1024;
const HOOK_TIMEOUT_SECS: u64 = 120;
const HOOK_OUTPUT_MAX_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeRepoConfig {
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub shared_directories: Vec<String>,
    #[serde(default)]
    pub includes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_script: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_script: Option<String>,
    #[serde(default)]
    pub wait_for_setup: bool,
}

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    format!("{:x}", h.finalize())
}

pub fn hook_hash(hook: &str, script: &str) -> String {
    sha256_hex(&format!("{hook}\0{script}"))
}

fn trust_store_path() -> PathBuf {
    crate::paths::base_dir().join("trusted-worktree-hooks.json")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustStore {
    /// canonical repo root -> set of trusted hook SHA-256 digests
    #[serde(default)]
    repos: BTreeMap<String, BTreeSet<String>>,
}

fn load_trust_store() -> TrustStore {
    let p = trust_store_path();
    let Ok(raw) = std::fs::read_to_string(&p) else {
        return TrustStore::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_trust_store(store: &TrustStore) -> Result<()> {
    let p = trust_store_path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(store)?)?;
    let _ = std::fs::rename(&tmp, &p).or_else(|_| {
        let _ = std::fs::remove_file(&p);
        std::fs::rename(&tmp, &p)
    });
    Ok(())
}

fn canonical_repo_key(repo_root: &Path) -> String {
    let canon = repo_root.canonicalize().unwrap_or_else(|_| repo_root.to_path_buf());
    crate::fsapi::strip_verbatim(&canon.to_string_lossy())
}

pub fn is_hook_trusted(repo_root: &Path, digest: &str) -> bool {
    let key = canonical_repo_key(repo_root);
    let store = load_trust_store();
    store.repos.get(&key).is_some_and(|set| set.contains(digest))
}

pub fn record_hook_trust(repo_root: &Path, digest: &str) -> Result<()> {
    let key = canonical_repo_key(repo_root);
    let mut store = load_trust_store();
    store.repos.entry(key).or_default().insert(digest.to_string());
    save_trust_store(&store)
}

fn sanitize_rel_entry(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if s.is_empty() || s.starts_with('#') {
        return None;
    }
    let norm = s.replace('\\', "/");
    let norm = norm.trim_start_matches("./").trim_end_matches('/');
    if norm.is_empty() || norm.starts_with('/') || norm.contains(':') {
        return None;
    }
    if norm.split('/').any(|c| c.is_empty() || c == "." || c == ".." || c == ".git") {
        return None;
    }
    Some(norm.to_string())
}

/// Minimal, strict YAML subset parser for `.yi/worktree.yaml`.
/// Supports top-level `scripts:`, `worktree:`, `setupAgentStartupPolicy:`, block scalars (`|`/`>`), and string lists.
pub fn parse_worktree_yaml(raw: &str) -> WorktreeRepoConfig {
    let mut cfg = WorktreeRepoConfig::default();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0usize;
    let mut section = String::new();
    let mut list_key = String::new();

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();

        if indent == 0 {
            list_key.clear();
            if let Some((k, rest)) = trimmed.split_once(':') {
                let key = k.trim();
                let val = rest.trim().trim_matches('"').trim_matches('\'');
                if key == "setupAgentStartupPolicy" {
                    cfg.wait_for_setup = val == "wait-for-setup";
                    section.clear();
                } else if val.is_empty() {
                    section = key.to_string();
                } else {
                    section.clear();
                }
            }
            i += 1;
            continue;
        }

        // Indented list item (`- foo`)
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(clean) = sanitize_rel_entry(item) {
                if section == "worktree" && list_key == "sharedDirectories" {
                    cfg.shared_directories.push(clean);
                } else if section == "worktree" && list_key == "include" {
                    cfg.includes.push(clean);
                }
            }
            i += 1;
            continue;
        }

        // Indented key: value inside a top-level section
        if let Some((k, rest)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = rest.trim();
            if section == "worktree" {
                if matches!(key, "sharedDirectories" | "include") {
                    list_key = key.to_string();
                    // Inline JSON-style array `[a, b]`
                    if val.starts_with('[') && val.ends_with(']') {
                        for part in val[1..val.len() - 1].split(',') {
                            if let Some(clean) = sanitize_rel_entry(part) {
                                if key == "sharedDirectories" {
                                    cfg.shared_directories.push(clean);
                                } else {
                                    cfg.includes.push(clean);
                                }
                            }
                        }
                        list_key.clear();
                    }
                } else {
                    list_key.clear();
                }
                i += 1;
                continue;
            }
            if section == "scripts" && matches!(key, "setup" | "archive" | "initialize") {
                list_key.clear();
                let script = if val == "|" || val == "|-" || val == ">" || val == ">-" {
                    let block_indent_min = indent + 1;
                    let mut block_lines: Vec<String> = Vec::new();
                    let mut base_indent: Option<usize> = None;
                    i += 1;
                    while i < lines.len() {
                        let bl = lines[i];
                        if bl.trim().is_empty() {
                            block_lines.push(String::new());
                            i += 1;
                            continue;
                        }
                        let bi = bl.len() - bl.trim_start_matches(' ').len();
                        if bi < block_indent_min {
                            break;
                        }
                        let strip = *base_indent.get_or_insert(bi);
                        let slice_at = strip.min(bl.len());
                        block_lines.push(bl[slice_at..].to_string());
                        i += 1;
                    }
                    while block_lines.last().is_some_and(|l| l.is_empty()) {
                        block_lines.pop();
                    }
                    block_lines.join("\n")
                } else {
                    i += 1;
                    val.trim_matches('"').trim_matches('\'').to_string()
                };
                if !script.trim().is_empty() {
                    if key == "archive" {
                        cfg.archive_script = Some(script);
                    } else if cfg.setup_script.is_none() || key == "setup" {
                        cfg.setup_script = Some(script);
                    }
                }
                continue;
            }
        }
        i += 1;
    }

    cfg
}

/// Load `.yi/worktree.yaml` plus `.worktreeinclude` from `repo_root`.
pub fn load_repo_config(repo_root: &Path) -> WorktreeRepoConfig {
    let mut cfg = WorktreeRepoConfig::default();
    let Ok(repo_canon) = repo_root.canonicalize() else {
        return cfg;
    };
    let safe_read_repo_file = |rel: &str| -> Option<String> {
        let p = repo_root.join(rel);
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if !meta.is_file() || meta.file_type().is_symlink() || (meta.len() as usize) > MAX_CONFIG_BYTES {
            return None;
        }
        let canon = p.canonicalize().ok()?;
        if !canon.starts_with(&repo_canon) {
            return None;
        }
        std::fs::read_to_string(&canon).ok()
    };
    for candidate in [".yi/worktree.yaml", ".yi/worktree.yml"] {
        if let Some(raw) = safe_read_repo_file(candidate) {
            cfg = parse_worktree_yaml(&raw);
            cfg.found = true;
            cfg.source = Some(candidate.to_string());
            break;
        }
    }
    if let Some(raw) = safe_read_repo_file(".worktreeinclude") {
        for line in raw.lines() {
            if let Some(clean) = sanitize_rel_entry(line) {
                if !cfg.includes.contains(&clean) {
                    cfg.includes.push(clean);
                }
            }
        }
        if !cfg.includes.is_empty() {
            cfg.found = true;
            if cfg.source.is_none() {
                cfg.source = Some(".worktreeinclude".into());
            }
        }
    }
    cfg
}

fn simple_wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = name.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_si = 0usize;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_si = si;
        } else if let Some(st) = star {
            pi = st + 1;
            match_si += 1;
            si = match_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn expand_include_pattern(main_repo: &Path, main_canon: &Path, rel: &str) -> Vec<String> {
    if !rel.contains('*') && !rel.contains('?') {
        return vec![rel.to_string()];
    }
    let (dir_rel, file_pat) = match rel.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", rel),
    };
    if dir_rel.contains('*') || dir_rel.contains('?') {
        return vec![];
    }
    let dir_path = if dir_rel.is_empty() {
        main_repo.to_path_buf()
    } else {
        main_repo.join(dir_rel)
    };
    let Ok(dir_canon) = dir_path.canonicalize() else {
        return vec![];
    };
    if !dir_canon.starts_with(main_canon) {
        return vec![];
    }
    let Ok(entries) = std::fs::read_dir(&dir_canon) else {
        return vec![];
    };
    let mut matched = Vec::new();
    for entry in entries.flatten().take(512) {
        let fname = entry.file_name().to_string_lossy().into_owned();
        if simple_wildcard_match(file_pat, &fname) {
            let full_rel = if dir_rel.is_empty() {
                fname
            } else {
                format!("{dir_rel}/{fname}")
            };
            matched.push(full_rel);
            if matched.len() >= 128 {
                break;
            }
        }
    }
    matched
}

/// Apply `worktree.sharedDirectories` (symlink/junction) and `worktree.include` / `.worktreeinclude` (copy)
/// safely during `gitops::prepare_worktree_env`. Only gitignored paths inside `main_repo` are touched.
pub fn apply_repo_worktree_files(main_repo: &Path, wt_dir: &Path, wt_canon: &Path) {
    let cfg = load_repo_config(main_repo);
    if !cfg.found {
        return;
    }
    let Ok(main_canon) = main_repo.canonicalize() else {
        return;
    };
    for rel in &cfg.shared_directories {
        let src = main_repo.join(rel);
        let Ok(src_canon) = src.canonicalize() else {
            continue;
        };
        if !src_canon.starts_with(&main_canon) || !src.is_dir() {
            continue;
        }
        if !crate::gitops::is_git_ignored(main_repo, rel) {
            continue;
        }
        let Some(dst) = crate::gitops::safe_worktree_dest(wt_dir, wt_canon, rel) else {
            continue;
        };
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if crate::gitops::link_dir(&src, &dst).is_ok() {
            crate::gitops::ensure_worktree_link_ignored(wt_dir, rel);
        }
    }
    for pattern in &cfg.includes {
        for rel in expand_include_pattern(main_repo, &main_canon, pattern) {
            let src = main_repo.join(&rel);
            let Ok(meta) = std::fs::symlink_metadata(&src) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INCLUDE_FILE_BYTES {
                continue;
            }
            let Ok(src_canon) = src.canonicalize() else {
                continue;
            };
            if !src_canon.starts_with(&main_canon) {
                continue;
            }
            if !crate::gitops::is_git_ignored(main_repo, &rel) || !crate::gitops::is_git_ignored(wt_dir, &rel) {
                continue;
            }
            let Some(dst) = crate::gitops::safe_worktree_dest(wt_dir, wt_canon, &rel) else {
                continue;
            };
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::copy(&src, &dst);
        }
    }
}

/// RPC `git.worktreeConfig`: inspect repo worktree config and whether its setup/archive hooks are already trusted.
pub fn inspect_worktree_config(cwd: &str) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(repo) = crate::gitops::main_repo_root(&dir).or_else(|| crate::gitops::repo_root(&dir)) else {
        return Ok(json!({ "found": false, "isWorktree": false }));
    };
    let is_worktree = crate::gitops::detect_existing_worktree(cwd).is_some();
    let cfg = load_repo_config(&repo);
    let setup_sha = cfg.setup_script.as_deref().map(|s| hook_hash("setup", s));
    let archive_sha = cfg.archive_script.as_deref().map(|s| hook_hash("archive", s));
    let setup_trusted = setup_sha.as_deref().is_some_and(|h| is_hook_trusted(&repo, h));
    let archive_trusted = archive_sha.as_deref().is_some_and(|h| is_hook_trusted(&repo, h));
    let setup_hook = cfg.setup_script.as_ref().zip(setup_sha.as_ref()).map(|(script, sha)| {
        json!({
            "script": script,
            "sha256": sha,
            "trusted": setup_trusted,
        })
    });
    let archive_hook = cfg.archive_script.as_ref().zip(archive_sha.as_ref()).map(|(script, sha)| {
        json!({
            "script": script,
            "sha256": sha,
            "trusted": archive_trusted,
        })
    });
    Ok(json!({
        "found": cfg.found,
        "isWorktree": is_worktree,
        "source": cfg.source,
        "configPath": cfg.source,
        "repoRoot": repo.display().to_string(),
        "sharedDirectories": cfg.shared_directories,
        "includes": cfg.includes,
        "includePatterns": cfg.includes,
        "setupScript": cfg.setup_script,
        "archiveScript": cfg.archive_script,
        "waitForSetup": cfg.wait_for_setup,
        "setupSha256": setup_sha,
        "archiveSha256": archive_sha,
        "setupTrusted": setup_trusted,
        "archiveTrusted": archive_trusted,
        "setupHook": setup_hook,
        "archiveHook": archive_hook,
    }))
}

/// Return custom `sharedDirectories` declared by `.yi/worktree.yaml` for this repo/worktree.
pub fn custom_shared_dirs(repo_or_wt: &Path) -> Vec<String> {
    let Some(repo) = crate::gitops::main_repo_root(repo_or_wt).or_else(|| crate::gitops::repo_root(repo_or_wt)) else {
        return Vec::new();
    };
    load_repo_config(&repo).shared_directories
}

const HOOK_PIPE_DRAIN_GRACE_MS: u64 = 300;

struct TailPipeCapture {
    buf: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl TailPipeCapture {
    fn collect_bounded(self) -> Vec<u8> {
        let _ = self.done.recv_timeout(std::time::Duration::from_millis(HOOK_PIPE_DRAIN_GRACE_MS));
        self.buf
            .lock()
            .map(|g| g.iter().copied().collect())
            .unwrap_or_default()
    }
}

fn spawn_tail_pipe_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    max_keep: usize,
) -> TailPipeCapture {
    let keep = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::with_capacity(
        max_keep.min(64 * 1024),
    )));
    let keep_bg = keep.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut g) = keep_bg.lock() {
                        for &b in &buf[..n] {
                            if g.len() >= max_keep {
                                g.pop_front();
                            }
                            g.push_back(b);
                        }
                    }
                }
            }
        }
        let _ = tx.send(());
    });
    TailPipeCapture { buf: keep, done: rx }
}

/// Best-effort execution of `scripts.archive` right before removing a worktree.
/// Only runs if the script hash is ALREADY trusted, or if `approve_sha256` explicitly matches
/// the current script's SHA-256 (in which case trust is recorded before executing).
pub fn run_trusted_archive_hook_if_any(repo_cwd: &str, worktree_path: &str, approve_sha256: Option<&str>) {
    let dir = crate::paths::expand(repo_cwd);
    let wt_dir = crate::paths::expand(worktree_path);
    if !wt_dir.is_dir() {
        return;
    }
    let Some(repo) = crate::gitops::main_repo_root(&dir).or_else(|| crate::gitops::repo_root(&dir)) else {
        return;
    };
    let cfg = load_repo_config(&repo);
    let Some(script) = cfg.archive_script.as_deref() else {
        return;
    };
    let digest = hook_hash("archive", script);
    let trusted = is_hook_trusted(&repo, &digest);
    if !trusted && approve_sha256 != Some(digest.as_str()) {
        return;
    }
    let _ = run_worktree_hook_with(repo_cwd, worktree_path, "archive", approve_sha256, false);
}

/// RPC `git.worktreeRunHook`: execute `setup` or `archive` script after verifying SHA-256 trust.
pub fn run_worktree_hook(
    cwd: &str,
    worktree_path: &str,
    hook: &str,
    trust_sha256: Option<&str>,
) -> Result<Value> {
    run_worktree_hook_with(cwd, worktree_path, hook, trust_sha256, false)
}

/// Extended entry point supporting `trust_only` (record trust for `archive` without executing yet).
pub fn run_worktree_hook_with(
    cwd: &str,
    worktree_path: &str,
    hook: &str,
    trust_sha256: Option<&str>,
    trust_only: bool,
) -> Result<Value> {
    if !matches!(hook, "setup" | "archive") {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "worktree.invalidHook",
            "hook must be 'setup' or 'archive'",
        )
        .into());
    }
    let dir = crate::paths::expand(cwd);
    let wt_dir = crate::paths::expand(worktree_path);
    if !wt_dir.is_dir() {
        return Err(AppError::coded(
            error_codes::NOT_FOUND,
            "worktree.dirNotFound",
            "Worktree directory not found",
        )
        .into());
    }
    let Some(repo) = crate::gitops::main_repo_root(&dir).or_else(|| crate::gitops::repo_root(&dir)) else {
        return Err(AppError::coded(error_codes::NOT_FOUND, "git.notRepo", "Not a Git repository").into());
    };
    // Verify `wt_dir` genuinely belongs to the same canonical Git repository as `cwd` so a trusted
    // repository's hook can never be executed in an arbitrary directory on disk.
    let Some(wt_repo) = crate::gitops::main_repo_root(&wt_dir).or_else(|| crate::gitops::repo_root(&wt_dir)) else {
        return Err(AppError::forbidden(
            "worktree.invalidPath",
            "Target directory does not belong to this Git repository",
        )
        .into());
    };
    let (Ok(repo_canon), Ok(wt_repo_canon)) = (repo.canonicalize(), wt_repo.canonicalize()) else {
        return Err(AppError::forbidden(
            "worktree.invalidPath",
            "Unable to verify worktree repository ownership",
        )
        .into());
    };
    if repo_canon != wt_repo_canon {
        return Err(AppError::forbidden(
            "worktree.invalidPath",
            "Target worktree directory does not belong to the trusted repository",
        )
        .into());
    }
    let cfg = load_repo_config(&repo);
    let script = match hook {
        "setup" => cfg.setup_script.as_deref(),
        "archive" => cfg.archive_script.as_deref(),
        _ => None,
    };
    let Some(script) = script else {
        return Ok(json!({ "ok": true, "skipped": true, "output": "", "exitCode": 0 }));
    };
    let digest = hook_hash(hook, script);
    let trusted = is_hook_trusted(&repo, &digest);
    if !trusted {
        if trust_sha256.is_some_and(|t| t == digest) {
            record_hook_trust(&repo, &digest)?;
        } else {
            return Err(AppError::forbidden(
                "worktree.hookUntrusted",
                "Worktree hook script requires explicit user approval before running",
            )
            .param("sha256", digest)
            .param("hook", hook)
            .into());
        }
    }

    if trust_only {
        return Ok(json!({
            "ok": true,
            "trusted": true,
            "skipped": true,
            "exitCode": 0,
            "output": "",
            "sha256": digest,
        }));
    }

    let wt_name = wt_dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let root_str = repo.to_string_lossy().into_owned();
    let wt_str = wt_dir.to_string_lossy().into_owned();

    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", script]);
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = std::process::Command::new("sh");
        c.args(["-e", "-c", script]);
        c
    };

    crate::tools::apply_effective_env(&mut cmd);
    cmd.current_dir(&wt_dir)
        .env("YI_ROOT_PATH", &root_str)
        .env("YI_WORKTREE_PATH", &wt_str)
        .env("YI_WORKSPACE_NAME", &wt_name)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    crate::proctree::prepare_std(&mut cmd);
    let mut child = cmd.spawn()?;
    let tree = crate::proctree::Tree::attach_std(&child);
    let pipe_keep = HOOK_OUTPUT_MAX_BYTES * 2;
    let stdout_cap = child.stdout.take().map(|r| spawn_tail_pipe_reader(r, pipe_keep));
    let stderr_cap = child.stderr.take().map(|r| spawn_tail_pipe_reader(r, pipe_keep));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(HOOK_TIMEOUT_SECS);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            tree.kill();
            let _ = child.kill();
            let _ = child.wait();
            drop(tree);
            return Err(AppError::timeout("worktree.hookTimeout", "Worktree hook timed out").into());
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    };
    // Tear down any remaining processes in the hook's job/process-group so pipe FDs close promptly,
    // and bound pipe drain to avoid hanging on detached grandchildren holding stdout/stderr open.
    drop(tree);
    let stdout_bytes = stdout_cap.map(TailPipeCapture::collect_bounded).unwrap_or_default();
    let stderr_bytes = stderr_cap.map(TailPipeCapture::collect_bounded).unwrap_or_default();
    let code = status.code().unwrap_or(-1);
    let mut combined = String::new();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    if !stdout.trim().is_empty() {
        combined.push_str(stdout.trim());
    }
    if !stderr.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr.trim());
    }
    if combined.len() > HOOK_OUTPUT_MAX_BYTES {
        let mut cut = combined.len() - HOOK_OUTPUT_MAX_BYTES;
        while !combined.is_char_boundary(cut) {
            cut += 1;
        }
        combined = format!("...[truncated]\n{}", &combined[cut..]);
    }
    if !status.success() {
        return Err(AppError::coded(
            error_codes::INTERNAL,
            "worktree.hookFailed",
            format!("Hook `{hook}` exited with code {code}: {combined}"),
        )
        .param("hook", hook)
        .param("code", code)
        .param("output", combined)
        .into());
    }
    Ok(json!({
        "ok": true,
        "exitCode": code,
        "output": combined,
        "sha256": digest,
    }))
}

/// Measure directory size without traversing symlinks/junctions so shared `node_modules` aren't double-counted.
fn dir_size_no_symlinks(root: &Path, max_entries: usize) -> (u64, i64) {
    let mut bytes = 0u64;
    let mut latest_ms = 0i64;
    let mut visited = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            visited += 1;
            if visited > max_entries {
                return (bytes, latest_ms);
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if let Ok(mod_t) = meta.modified() {
                if let Ok(dur) = mod_t.duration_since(std::time::UNIX_EPOCH) {
                    latest_ms = latest_ms.max(dur.as_millis() as i64);
                }
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    (bytes, latest_ms)
}

/// RPC `git.worktreeDiskUsage`: inspect managed worktrees under `worktree_root`, disk footprint, merge/clean status, and bound sessions.
pub fn worktree_disk_usage(wt_root: &Path, sessions: &[SessionInfo]) -> Result<Value> {
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let mut reclaimable_bytes = 0u64;
    if wt_root.is_dir() {
        if let Ok(repo_dirs) = std::fs::read_dir(wt_root) {
            for repo_entry in repo_dirs.flatten() {
                if !repo_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                let Ok(wt_dirs) = std::fs::read_dir(repo_entry.path()) else { continue };
                for wt_entry in wt_dirs.flatten() {
                    if !wt_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                        continue;
                    }
                    let wt_path = wt_entry.path();
                    let wt_str = crate::fsapi::strip_verbatim(&wt_path.to_string_lossy());
                    let wt_canon = wt_path.canonicalize().ok();
                    let (size_bytes, modified_at) = dir_size_no_symlinks(&wt_path, 60_000);
                    total_bytes = total_bytes.saturating_add(size_bytes);

                    let detected = crate::gitops::detect_existing_worktree(&wt_str);
                    let branch = detected
                        .as_ref()
                        .map(|w| w.branch.clone())
                        .or_else(|| crate::gitops::current_branch(&wt_path));
                    let repo_root = detected.as_ref().map(|w| w.repo_root.clone());
                    let clean_and_merged = detected
                        .as_ref()
                        .is_some_and(|w| crate::gitops::worktree_is_clean_and_merged(&wt_str, w));

                    let bound_session_ids: Vec<String> = sessions
                        .iter()
                        .filter(|s| s.parent_id.is_none() && s.workspace_dir.is_none())
                        .filter(|s| {
                            let sp = crate::paths::expand(&s.cwd);
                            let sc = sp.canonicalize().unwrap_or(sp);
                            wt_canon.as_ref().is_some_and(|wc| sc == *wc || sc.starts_with(wc))
                        })
                        .map(|s| s.id.clone())
                        .collect();

                    let reclaimable = clean_and_merged && bound_session_ids.is_empty();
                    if reclaimable {
                        reclaimable_bytes = reclaimable_bytes.saturating_add(size_bytes);
                    }
                    entries.push(json!({
                        "path": wt_str,
                        "name": wt_entry.file_name().to_string_lossy(),
                        "repoRoot": repo_root,
                        "branch": branch,
                        "sizeBytes": size_bytes,
                        "modifiedAt": modified_at,
                        "cleanAndMerged": clean_and_merged,
                        "reclaimable": reclaimable,
                        "sessionCount": bound_session_ids.len(),
                        "boundSessionIds": bound_session_ids,
                    }));
                }
            }
        }
    }
    entries.sort_by(|a, b| {
        b["sizeBytes"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["sizeBytes"].as_u64().unwrap_or(0))
    });
    Ok(json!({
        "root": wt_root.display().to_string(),
        "totalBytes": total_bytes,
        "reclaimableBytes": reclaimable_bytes,
        "entries": entries,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worktree_yaml_scripts_and_shared_dirs() {
        let yaml = r#"
setupAgentStartupPolicy: wait-for-setup
worktree:
  sharedDirectories:
    - node_modules
    - target
    - ../escape
  include:
    - .env.local
    - /etc/passwd
scripts:
  setup: |
    pnpm install
    echo "ready"
  archive: |
    docker compose down
"#;
        let cfg = parse_worktree_yaml(yaml);
        assert!(cfg.wait_for_setup);
        assert_eq!(cfg.shared_directories, vec!["node_modules", "target"]);
        assert_eq!(cfg.includes, vec![".env.local"]);
        assert_eq!(cfg.setup_script.as_deref(), Some("pnpm install\necho \"ready\""));
        assert_eq!(cfg.archive_script.as_deref(), Some("docker compose down"));
    }

    #[test]
    fn untrusted_hook_rejected_until_approved() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&repo)
            .output()
            .unwrap();
        std::fs::create_dir_all(repo.join(".yi")).unwrap();
        std::fs::write(repo.join(".yi/worktree.yaml"), "scripts:\n  setup: |\n    echo hi\n").unwrap();
        let err = run_worktree_hook(repo.to_str().unwrap(), repo.to_str().unwrap(), "setup", None).unwrap_err();
        let ae = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(ae.key(), Some("worktree.hookUntrusted"));
    }

    #[test]
    fn rejects_foreign_worktree_path_and_expands_wildcards() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        for r in [&repo_a, &repo_b] {
            std::process::Command::new("git")
                .args(["init"])
                .env("GIT_OPTIONAL_LOCKS", "0")
                .current_dir(r)
                .output()
                .unwrap();
        }
        std::fs::create_dir_all(repo_a.join(".yi")).unwrap();
        std::fs::write(repo_a.join(".yi/worktree.yaml"), "scripts:\n  setup: |\n    echo hi\n").unwrap();
        let err = run_worktree_hook(repo_a.to_str().unwrap(), repo_b.to_str().unwrap(), "setup", None).unwrap_err();
        let ae = err.downcast_ref::<AppError>().expect("AppError");
        assert_eq!(ae.key(), Some("worktree.invalidPath"));

        // Verify .env* wildcard expansion stays strictly inside repo root
        std::fs::write(repo_a.join(".env.local"), "A=1\n").unwrap();
        std::fs::write(repo_a.join(".env.test"), "B=2\n").unwrap();
        std::fs::write(repo_a.join("README.md"), "doc\n").unwrap();
        let repo_a_canon = repo_a.canonicalize().unwrap();
        let mut matched = expand_include_pattern(&repo_a, &repo_a_canon, ".env*");
        matched.sort();
        assert_eq!(matched, vec![".env.local", ".env.test"]);
        assert!(expand_include_pattern(&repo_a, &repo_a_canon, "../escape*").is_empty());
    }

    #[test]
    fn large_pipe_output_over_128kb_drains_without_deadlock() {
        // Emit >160 KiB to stdout and >160 KiB to stderr; without concurrent draining threads this blocks
        // forever in the OS pipe buffer (4-64 KiB) before child exit.
        #[cfg(windows)]
        let mut cmd = {
            let mut c = std::process::Command::new("powershell");
            c.args([
                "-NoProfile",
                "-Command",
                "$line = 'X' * 100; 1..1700 | ForEach-Object { [Console]::Out.WriteLine($line); [Console]::Error.WriteLine($line) }",
            ]);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = std::process::Command::new("sh");
            c.args([
                "-c",
                "i=0; line='XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX'; while [ $i -lt 1700 ]; do printf '%s\\n' \"$line\"; printf '%s\\n' \"$line\" >&2; i=$((i+1)); done",
            ]);
            c
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let out_h = child.stdout.take().map(|r| spawn_tail_pipe_reader(r, HOOK_OUTPUT_MAX_BYTES * 2));
        let err_h = child.stderr.take().map(|r| spawn_tail_pipe_reader(r, HOOK_OUTPUT_MAX_BYTES * 2));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let st = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child with >160KiB stdout/stderr deadlocked on pipe buffer"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        assert!(st.success());
        let out_bytes = out_h.unwrap().collect_bounded();
        let err_bytes = err_h.unwrap().collect_bounded();
        assert_eq!(out_bytes.len(), HOOK_OUTPUT_MAX_BYTES * 2);
        assert_eq!(err_bytes.len(), HOOK_OUTPUT_MAX_BYTES * 2);
    }

    #[test]
    fn hook_grandchild_holding_stdout_and_trust_only_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::process::Command::new("git")
            .args(["init"])
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(&repo)
            .output()
            .unwrap();
        #[cfg(windows)]
        let yaml = "scripts:\n  setup: |\n    echo hook-ok\n    start /B cmd /C \"ping -n 15 127.0.0.1 >nul\"\n  archive: |\n    echo archived\n";
        #[cfg(not(windows))]
        let yaml = "scripts:\n  setup: |\n    echo hook-ok\n    (sleep 15 &) >/dev/null 2>&1 || true\n  archive: |\n    echo archived\n";
        std::fs::create_dir_all(repo.join(".yi")).unwrap();
        std::fs::write(repo.join(".yi/worktree.yaml"), yaml).unwrap();

        let cfg = inspect_worktree_config(repo.to_str().unwrap()).unwrap();
        let setup_sha = cfg["setupSha256"].as_str().unwrap().to_string();
        let archive_sha = cfg["archiveSha256"].as_str().unwrap().to_string();

        // Pre-trust archive hook with trust_only=true without executing it
        let trusted = run_worktree_hook_with(
            repo.to_str().unwrap(),
            repo.to_str().unwrap(),
            "archive",
            Some(&archive_sha),
            true,
        )
        .unwrap();
        assert_eq!(trusted["trusted"], true);
        assert_eq!(trusted["skipped"], true);

        // Setup hook spawning a background sleeper grandchild must return promptly instead of hanging on pipe EOF
        let t0 = std::time::Instant::now();
        let res = run_worktree_hook_with(
            repo.to_str().unwrap(),
            repo.to_str().unwrap(),
            "setup",
            Some(&setup_sha),
            false,
        )
        .unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(8), "hook hung for {:?}", t0.elapsed());
        assert_eq!(res["ok"], true);
        assert!(res["output"].as_str().unwrap_or("").contains("hook-ok"));
    }
}
