//! git operations for summarizing session changes: which files changed and their diffs, discarding changes, committing.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use yi_proto::{error_codes, AppError, ErrorDetail};

fn git_exec_failed(e: std::io::Error) -> anyhow::Error {
    AppError::i18n(
        "git.execFailed",
        format!("Failed to run git (is git installed?): {e}"),
    )
    .param("cause", e.to_string())
    .into()
}

fn git_wait_failed(e: std::io::Error) -> anyhow::Error {
    AppError::i18n(
        "git.waitFailed",
        format!("Failed while waiting for git process: {e}"),
    )
    .param("cause", e.to_string())
    .into()
}

fn not_git_repo() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.notRepo",
        "Not a Git repository",
    )
    .into()
}

fn invalid_path(path: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidPath",
        format!("Invalid path: {path}"),
    )
    .param("path", path)
    .into()
}

fn invalid_commit(rev: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidCommit",
        format!("Invalid commit reference: {rev}"),
    )
    .param("rev", rev)
    .into()
}

fn invalid_branch_name(branch: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidBranchName",
        format!("Invalid branch name: {branch}"),
    )
    .param("branch", branch)
    .into()
}

fn invalid_remote_branch(branch: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidRemoteBranch",
        format!("Invalid remote branch name: {branch}"),
    )
    .param("branch", branch)
    .into()
}

fn invalid_base_ref(base: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidBaseRef",
        format!("Invalid base reference: {base}"),
    )
    .param("base", base)
    .into()
}

fn invalid_remote_name(remote: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidRemoteName",
        format!("Invalid remote name: {remote}"),
    )
    .param("remote", remote)
    .into()
}

fn branch_not_found(branch: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "git.branchNotFound",
        format!("Branch not found: {branch}"),
    )
    .param("branch", branch)
    .into()
}

fn branch_already_exists(branch: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::ALREADY_EXISTS,
        "git.branchAlreadyExists",
        format!("Branch already exists: {branch}"),
    )
    .param("branch", branch)
    .into()
}

fn branch_not_merged(branch: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::BRANCH_NOT_MERGED,
        "git.branchNotMerged",
        format!("Branch '{branch}' is not fully merged"),
    )
    .param("branch", branch)
    .into()
}

fn worktree_not_found(path: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "git.worktreeNotFound",
        format!("Worktree not found: {path}"),
    )
    .param("path", path)
    .into()
}

fn ref_not_found(r: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "git.refNotFound",
        format!("Branch or commit not found: {r}"),
    )
    .param("ref", r)
    .into()
}

fn invalid_checkpoint_ref(r: &str) -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "git.invalidCheckpointRef",
        format!("Invalid checkpoint reference: {r}"),
    )
    .param("ref", r)
    .into()
}

/// Size limit for a single file's diff; larger ones just get a notice
const DIFF_MAX: usize = 200 * 1024;
/// At most this many changed files are returned (VS Code's git.statusLimit default): a repo without a .gitignore for
/// node_modules and the like can list hundreds of thousands, and the panel polls every 10 s
const STATUS_MAX: usize = 10_000;
/// Separate cap for ignored paths (`git status --ignored=matching`) so ignored entries never crowd out changed files
const IGNORED_MAX: usize = 10_000;
/// New files beyond this many don't get their lines counted (that reads each file)
const COUNT_MAX: usize = 2_000;
/// Prefix for hidden per-turn checkpoint git refs (never appears in `git branch` or `git log`)
pub const CHECKPOINT_PREFIX: &str = "refs/yi/checkpoints/";
/// Skip capturing a checkpoint when untracked non-ignored files exceed these limits
const CHECKPOINT_MAX_UNTRACKED_FILES: usize = 2_000;
const CHECKPOINT_MAX_UNTRACKED_BYTES: u64 = 50 * 1024 * 1024;

fn git_cmd(cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.quotepath=false", "-c", "protocol.ext.allow=never"])
        .args(args)
        .current_dir(cwd);
    // Read-only commands like status may otherwise take index.lock to refresh the index; the panel polls status, and an
    // agent's git commit landing at the same moment would fail with "index.lock exists" (VS Code sets the same)
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    // Clear inherited pathspec env vars so per-path `:(literal)` stays exact and case-sensitive,
    // commands that reject pathspec magic (`ls-tree`, `check-ignore`) never fail, and hooks never inherit them.
    cmd.env_remove("GIT_LITERAL_PATHSPECS");
    cmd.env_remove("GIT_ICASE_PATHSPECS");
    cmd.env_remove("GIT_GLOB_PATHSPECS");
    cmd.env_remove("GIT_NOGLOB_PATHSPECS");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Prefix a repo-relative path with `:(literal)` so Git treats glob characters (`*`, `?`, `[...]`)
/// and leading `:` literally without leaking `GIT_LITERAL_PATHSPECS=1` into git hooks.
fn literal_pathspec(path: &str) -> String {
    format!(":(literal){path}")
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    git_cmd(cwd, args)
        .stdin(Stdio::null())
        .output()
        .map_err(git_exec_failed)
}

fn git_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<std::process::Output> {
    let mut cmd = git_cmd(cwd, args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .output()
        .map_err(git_exec_failed)
}

fn git_env_ok(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let out = git_env(cwd, args, envs)?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn git_stdin(cwd: &Path, args: &[&str], envs: &[(&str, &str)], input: &[u8]) -> Result<std::process::Output> {
    use std::io::Write;
    let mut cmd = git_cmd(cwd, args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(git_exec_failed)?;
    // Write stdin on a scoped thread while wait_with_output drains stdout/stderr so large payloads cannot deadlock.
    let stdin = child.stdin.take();
    std::thread::scope(|s| {
        let writer = s.spawn(move || {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(input);
            }
        });
        let out = child
            .wait_with_output()
            .map_err(git_wait_failed);
        let _ = writer.join();
        out
    })
}

fn git_stdin_ok(cwd: &Path, args: &[&str], envs: &[(&str, &str)], input: &[u8]) -> Result<String> {
    let out = git_stdin(cwd, args, envs, input)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        bail!("{msg}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Validate a hidden checkpoint ref name (`refs/yi/checkpoints/<sid>/<name>`)
pub fn is_valid_checkpoint_ref(rev: &str) -> bool {
    let Some(rest) = rev.strip_prefix(CHECKPOINT_PREFIX) else {
        return false;
    };
    if rest.is_empty() || rest.len() > 160 || rest.contains("..") {
        return false;
    }
    let mut parts = rest.split('/');
    let Some(sid) = parts.next() else { return false };
    let Some(name) = parts.next() else { return false };
    if parts.next().is_some() {
        return false;
    }
    let ok_seg = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['-', '.'])
            && !s.ends_with('.')
            && !s.ends_with(".lock")
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    ok_seg(sid) && ok_seg(name)
}

pub(crate) fn git_ok(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = git(cwd, args)?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Repository root; None if not a git repo
pub(crate) fn repo_root(cwd: &Path) -> Option<std::path::PathBuf> {
    git_ok(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .map(|s| std::path::PathBuf::from(s.trim()))
}

/// Main working tree root of the repository containing `cwd` (resolves linked worktrees back to the primary checkout)
pub fn main_repo_root(cwd: &Path) -> Option<std::path::PathBuf> {
    let root = repo_root(cwd)?;
    if let Ok(out) = git_ok(&root, &["worktree", "list", "--porcelain"]) {
        for line in out.lines() {
            if let Some(raw) = line.strip_prefix("worktree ") {
                let p = std::path::PathBuf::from(native_worktree_path(raw.trim()));
                if p.is_dir() {
                    return Some(p);
                }
                break;
            }
        }
    }
    Some(root)
}

/// Normalize a tool-reported file path (relative to `cwd` or absolute) into a repo-relative forward-slash path
pub fn normalize_repo_rel(cwd: &str, raw: &str) -> Option<String> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir)?;
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.clone());
    let root_key = norm_path_key(&root_canon.to_string_lossy());
    let raw_trimmed = raw.trim();
    if raw_trimmed.is_empty() {
        return None;
    }
    let p = Path::new(raw_trimmed);
    let joined = if p.is_absolute() {
        // Canonicalize the deepest existing ancestor so symlinked roots (e.g. /tmp -> /private/tmp) match `root_canon`.
        let mut cur = p.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !cur.exists() {
            let Some(name) = cur.file_name() else { break };
            tail.push(name.to_os_string());
            if !cur.pop() {
                break;
            }
        }
        let mut base = cur.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if cur.exists() {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            base
        } else {
            p.to_path_buf()
        }
    } else {
        let dir_canon = dir.canonicalize().unwrap_or(dir);
        dir_canon.join(p)
    };
    let mut comps: Vec<String> = Vec::new();
    let s = joined.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/");
    let has_leading_slash = s.starts_with('/');
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if comps.pop().is_none() {
                    return None;
                }
            }
            other => comps.push(other.to_string()),
        }
    }
    let cleaned = if has_leading_slash {
        format!("/{}", comps.join("/"))
    } else {
        comps.join("/")
    };
    let cleaned_key = if cfg!(windows) {
        cleaned.to_ascii_lowercase()
    } else {
        cleaned.clone()
    };
    let prefix = format!("{root_key}/");
    if !cleaned_key.starts_with(&prefix) {
        return None;
    }
    let rel = cleaned[prefix.len()..].to_string();
    if rel.is_empty() || check_paths(std::slice::from_ref(&rel)).is_err() {
        return None;
    }
    Some(rel)
}

/// Paths must stay inside the repo, so things like ../ or absolute paths can't escape it.
/// Leading `-` filenames (e.g. `-draft.txt`) are allowed and always passed after `--` with `:(literal)` pathspecs.
pub(crate) fn check_paths(paths: &[String]) -> Result<()> {
    use std::path::Component;
    for p in paths {
        if p.is_empty()
            || p.contains('\0')
            || p.starts_with(['/', '\\'])
            || Path::new(p).is_absolute()
            || Path::new(p).components().any(|c| matches!(c, Component::Prefix(_) | Component::RootDir | Component::ParentDir))
            || p.split(['/', '\\']).any(|c| c == "..")
        {
            return Err(invalid_path(p));
        }
    }
    Ok(())
}

/// Working tree changes relative to HEAD. Paths are relative to the repo root
pub fn changes(cwd: &str) -> Result<Value> {
    changes_with(cwd, true, None)
}

/// Expand requested paths with any staged rename/copy counterpart so `git status -- <paths>` still detects `R`/`C`.
fn expand_staged_rename_paths(root: &Path, paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = paths.to_vec();
    let Ok(diff) = git_ok(root, &["diff", "--cached", "--diff-filter=RC", "--name-status", "-M", "-z"]) else {
        return out;
    };
    let mut it = diff.split('\0').filter(|s| !s.is_empty());
    while let Some(status) = it.next() {
        if !(status.starts_with('R') || status.starts_with('C')) {
            continue;
        }
        let Some(old_path) = it.next() else { break };
        let Some(new_path) = it.next() else { break };
        if paths.iter().any(|p| p == old_path || p == new_path) {
            if !out.iter().any(|p| p == old_path) {
                out.push(old_path.to_string());
            }
            if !out.iter().any(|p| p == new_path) {
                out.push(new_path.to_string());
            }
        }
    }
    out
}

/// with_diff=false only lists statuses without diffs (running git diff per file is slow in a big repo with many changes);
/// if only is given, return just those paths (relative to the repo root), used to fetch one file's diff
pub fn changes_with(cwd: &str, with_diff: bool, only: Option<&[String]>) -> Result<Value> {
    if let Some(o) = only {
        check_paths(o)?;
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "files": [], "ignored": [] }));
    };
    let branch = git_ok(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    // Current commit: the frontend refreshes the commit history when it changes (null in a repo with no commits yet)
    let head = git_ok(&root, &["rev-parse", "--verify", "-q", "HEAD"]).ok().map(|s| s.trim().to_string());
    if only.is_some_and(|o| o.is_empty()) {
        return Ok(json!({
            "repo": root.display().to_string(),
            "branch": branch.trim(),
            "head": head,
            "total": Value::Null,
            "files": [],
            "ignored": [],
        }));
    }
    let expanded_only: Option<Vec<String>> = only
        .filter(|p| !p.is_empty())
        .map(|p| expand_staged_rename_paths(&root, p));
    let effective_only = expanded_only.as_deref().or(only);
    // Include ignored entries only for full listings; --ignored=matching stops at ignored directory boundaries
    // (avoiding a walk into node_modules/target), falling back for very old git (< 2.16) that lacks it
    let status = match effective_only {
        None => git_ok(&root, &["status", "--porcelain=v1", "-b", "-z", "-uall", "--ignored=matching"])
            .or_else(|_| git_ok(&root, &["status", "--porcelain=v1", "-b", "-z", "-uall"]))?,
        Some(paths) => {
            let lit: Vec<String> = paths.iter().map(|p| literal_pathspec(p)).collect();
            let mut args = vec!["status", "--porcelain=v1", "-z", "-uall", "--"];
            args.extend(lit.iter().map(String::as_str));
            git_ok(&root, &args)?
        }
    };
    let empty_tree = if head.is_none() {
        empty_tree_oid(&root).unwrap_or_else(|_| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string())
    } else {
        String::new()
    };
    let diff_base = if head.is_some() { "HEAD" } else { empty_tree.as_str() };
    let stats = numstat(&root, diff_base, effective_only);
    let root_canon = root.canonicalize().ok();
    let mut files = vec![];
    let mut ignored = vec![];
    let mut ahead: Option<u64> = None;
    let mut behind: Option<u64> = None;
    let (mut total, mut counted) = (0usize, 0usize);
    let mut it = status.split('\0').filter(|s| !s.is_empty());
    while let Some(entry) = it.next() {
        if entry.starts_with("## ") {
            let (a, b) = parse_status_branch_track(entry);
            ahead = a;
            behind = b;
            continue;
        }
        if entry.len() < 4 {
            continue;
        }
        let (xy_raw, path) = entry.split_at(3);
        let xy = &xy_raw[..2];
        let code = xy.trim().to_string();
        if code == "!!" {
            if ignored.len() < IGNORED_MAX {
                ignored.push(path.to_string());
            }
            continue;
        }
        total += 1;
        let xb = xy.as_bytes()[0];
        let yb = xy.as_bytes()[1];
        let is_rename = xb == b'R' || yb == b'R';
        let is_copy = xb == b'C' || yb == b'C';
        // Rename/copy entries are followed by the original path; only renames carry oldPath so copies never delete their source.
        let old_path: Option<String> = if is_rename || is_copy {
            let orig = it.next();
            if is_rename {
                orig.map(str::to_string)
            } else {
                None
            }
        } else {
            None
        };
        if only.is_some_and(|o| !o.iter().any(|x| x == path || old_path.as_deref() == Some(x.as_str())))
            || files.len() >= STATUS_MAX
        {
            continue;
        }
        let untracked = code == "??";
        let diff = if !with_diff {
            String::new()
        } else if untracked {
            untracked_diff(&root, root_canon.as_deref(), path)
        } else {
            let d = if let Some(ref old) = old_path {
                let lit_old = literal_pathspec(old);
                let lit_path = literal_pathspec(path);
                git_ok(&root, &["diff", diff_base, "-M", "--no-color", "--", &lit_old, &lit_path])
                    .or_else(|_| git_ok(&root, &["diff", "--cached", "-M", "--no-color", "--", &lit_old, &lit_path]))
                    .unwrap_or_default()
            } else {
                let lit_path = literal_pathspec(path);
                git_ok(&root, &["diff", diff_base, "--no-color", "--", &lit_path])
                    .or_else(|_| git_ok(&root, &["diff", "--cached", "--no-color", "--", &lit_path]))
                    .unwrap_or_default()
            };
            if d.len() > DIFF_MAX {
                String::new()
            } else {
                d
            }
        };
        // Lines added / removed: null for binaries, files too large, and repos without HEAD
        let (added, deleted) = if untracked {
            counted += 1;
            (if counted <= COUNT_MAX { count_lines(&root, root_canon.as_deref(), path) } else { None }, Some(0))
        } else {
            stats.get(path).copied().unwrap_or((None, None))
        };
        let mut item = json!({
            "path": path,
            "status": if untracked { "new".to_string() } else { code },
            "diff": diff,
            "added": added,
            "deleted": deleted,
        });
        if let Some(old) = old_path {
            item["oldPath"] = json!(old);
        }
        files.push(item);
    }
    let mut res = json!({
        "repo": root.display().to_string(),
        "branch": branch.trim(),
        "head": head,
        // Total number of changed files, set only when more than STATUS_MAX were left out
        "total": if only.is_none() && total > files.len() { Some(total) } else { None },
        "files": files,
        // Ignored paths relative to the repo root (directories end with '/')
        "ignored": ignored,
    });
    if only.is_none() {
        res["ahead"] = json!(ahead);
        res["behind"] = json!(behind);
    }
    Ok(res)
}

/// Lines added/removed relative to `base` (HEAD or Git's empty tree for unborn HEAD) for tracked files,
/// computed in one git diff --numstat (no per-file diff runs); git reports "-" for binary files, recorded as None
fn numstat(root: &Path, base: &str, only: Option<&[String]>) -> std::collections::HashMap<String, (Option<u64>, Option<u64>)> {
    let mut m = std::collections::HashMap::new();
    let lit: Vec<String> = only
        .filter(|p| !p.is_empty())
        .map(|paths| paths.iter().map(|p| literal_pathspec(p)).collect())
        .unwrap_or_default();
    let run = |base_arg: &str| {
        let mut args = vec!["diff", base_arg, "--numstat", "-z", "--no-renames"];
        if !lit.is_empty() {
            args.push("--");
            args.extend(lit.iter().map(String::as_str));
        }
        git_ok(root, &args)
    };
    let Ok(out) = run(base).or_else(|_| run("--cached")) else {
        return m;
    };
    for rec in out.split('\0').filter(|s| !s.is_empty()) {
        let mut it = rec.splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        m.insert(path.to_string(), (a.parse().ok(), d.parse().ok()));
    }
    m
}

/// Line count of a new file; symlinks count as 1 without following; not counted for files too large, binary, or outside the repo
fn count_lines(root: &Path, can_root: Option<&Path>, rel: &str) -> Option<u64> {
    let full = root.join(rel);
    let meta = std::fs::symlink_metadata(&full).ok()?;
    if meta.file_type().is_symlink() {
        return Some(1);
    }
    if !meta.is_file() || meta.len() as usize > DIFF_MAX {
        return None;
    }
    let owned_root;
    let can_root = match can_root {
        Some(r) => r,
        None => {
            owned_root = root.canonicalize().ok()?;
            &owned_root
        }
    };
    let can_full = full.canonicalize().ok()?;
    if !can_full.starts_with(can_root) {
        return None;
    }
    let b = std::fs::read(&can_full).ok()?;
    if b.iter().take(8000).any(|&c| c == 0) {
        return None;
    }
    let n = b.iter().filter(|&&c| c == b'\n').count() + usize::from(b.last().is_some_and(|&c| c != b'\n'));
    Some(n as u64)
}

/// Field / record separators for git log --format (control characters that can't appear in a commit subject)
const FS: char = '\x1f';
const RS: char = '\x1e';

fn parse_log_records(out: &str) -> Vec<Value> {
    out.split(RS)
        .map(|r| r.trim_start_matches('\n'))
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            let f: Vec<&str> = r.splitn(7, FS).collect();
            let [hash, short, parents, author, time, refs, subject] = f[..] else {
                return None;
            };
            Some(json!({
                "hash": hash,
                "short": short,
                "parents": parents.split(' ').filter(|p| !p.is_empty()).collect::<Vec<_>>(),
                "author": author,
                "time": time.parse::<i64>().unwrap_or(0),
                "refs": refs.split(", ").filter(|x| !x.is_empty()).collect::<Vec<_>>(),
                "subject": subject,
            }))
        })
        .collect()
}

/// Commit history of HEAD, newest first; skip/limit page through it, more says whether there are older commits
pub fn log(cwd: &str, skip: usize, limit: usize) -> Result<Value> {
    log_with(cwd, skip, limit, None)
}

/// Commit history of HEAD with optional case-insensitive search across subject, author, hash, and refs
pub fn log_with(cwd: &str, skip: usize, limit: usize, query: Option<&str>) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "commits": [], "more": false }));
    };
    let repo = root.display().to_string();
    // New repo with no commits yet: no HEAD
    if !git(&root, &["rev-parse", "--verify", "-q", "HEAD"])?.status.success() {
        return Ok(json!({ "repo": repo, "commits": [], "more": false }));
    }
    let fmt = format!("--format=%H{FS}%h{FS}%P{FS}%an{FS}%at{FS}%D{FS}%s{RS}");
    let q = query.map(str::trim).filter(|s| !s.is_empty());
    let Some(q) = q else {
        let (skip_arg, n_arg) = (format!("--skip={skip}"), format!("-n{}", limit + 1));
        let out = git_ok(&root, &["log", &fmt, &skip_arg, &n_arg, "HEAD", "--"])?;
        let mut commits = parse_log_records(&out);
        let more = commits.len() > limit;
        commits.truncate(limit);
        return Ok(json!({ "repo": repo, "commits": commits, "more": more }));
    };

    let q_lower = q.to_lowercase();
    let out = git_ok(&root, &["log", &fmt, "-n500", "HEAD", "--"])?;
    let mut matched: Vec<Value> = parse_log_records(&out)
        .into_iter()
        .filter(|c| {
            let hit = |k: &str| c[k].as_str().is_some_and(|s| s.to_lowercase().contains(&q_lower));
            hit("subject")
                || hit("author")
                || hit("hash")
                || hit("short")
                || c["refs"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|r| r.as_str().is_some_and(|s| s.to_lowercase().contains(&q_lower))))
        })
        .collect();

    // If the user pasted a valid commit hash outside the latest 500 commits, resolve and prepend it
    if q.len() >= 4 && q.len() <= 64 && q.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(full) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{q}^{{commit}}")]) {
            let full = full.trim();
            if !full.is_empty() && !matched.iter().any(|c| c["hash"].as_str() == Some(full)) {
                if let Ok(one) = git_ok(&root, &["log", "-1", &fmt, full, "--"]) {
                    if let Some(item) = parse_log_records(&one).into_iter().next() {
                        matched.insert(0, item);
                    }
                }
            }
        }
    }

    let more = matched.len() > skip.saturating_add(limit);
    let commits: Vec<Value> = matched.into_iter().skip(skip).take(limit).collect();
    Ok(json!({ "repo": repo, "commits": commits, "more": more }))
}

/// A commit's changes relative to its first parent (a merge shows what it brought into the current branch; the first commit is compared with the empty tree).
/// Without paths only statuses and line counts are listed; diffs are returned for the files in paths (relative to the repo root)
pub fn show(cwd: &str, hash: &str, only: Option<&[String]>) -> Result<Value> {
    if hash.len() < 4 || hash.len() > 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid_commit(hash));
    }
    if let Some(o) = only {
        check_paths(o)?;
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let full = git_ok(&root, &["rev-parse", "--verify", &format!("{hash}^{{commit}}")])?.trim().to_string();
    let parent = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{full}^1")]).ok().map(|s| s.trim().to_string());
    // No parent: compare with the empty tree (hash-object computes it in the repo's own hash format)
    let base = match &parent {
        Some(p) => p.clone(),
        None => git_ok(&root, &["hash-object", "-t", "tree", "--stdin"])?.trim().to_string(),
    };
    let info = git_ok(&root, &["log", "-1", &format!("--format=%an{FS}%at{FS}%B"), &full, "--"])?;
    let mut it = info.splitn(3, FS);
    let (author, time, message) = (it.next().unwrap_or(""), it.next().unwrap_or("0"), it.next().unwrap_or(""));

    let mut files = vec![];
    if !only.is_some_and(|o| o.is_empty()) {
        let mut num_args = vec!["diff", "--numstat", "-z", "--no-renames", &base, &full];
        let mut name_args = vec!["diff", "--name-status", "-z", "--no-renames", &base, &full];
        let lit: Vec<String> = only
            .filter(|p| !p.is_empty())
            .map(|paths| paths.iter().map(|p| literal_pathspec(p)).collect())
            .unwrap_or_default();
        if !lit.is_empty() {
            num_args.push("--");
            num_args.extend(lit.iter().map(String::as_str));
            name_args.push("--");
            name_args.extend(lit.iter().map(String::as_str));
        }
        let mut stats = std::collections::HashMap::new();
        for rec in git_ok(&root, &num_args)?.split('\0').filter(|s| !s.is_empty()) {
            let mut f = rec.splitn(3, '\t');
            if let (Some(a), Some(d), Some(path)) = (f.next(), f.next(), f.next()) {
                stats.insert(path.to_string(), (a.parse::<u64>().ok(), d.parse::<u64>().ok()));
            }
        }
        let names = git_ok(&root, &name_args)?;
        let mut parts = names.split('\0').filter(|s| !s.is_empty());
        while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
            if only.is_some_and(|o| !o.iter().any(|x| x == path)) {
                continue;
            }
            let diff = if only.is_some() {
                let lit_path = literal_pathspec(path);
                let d = git_ok(&root, &["diff", "--no-color", &base, &full, "--", &lit_path]).unwrap_or_default();
                if d.len() > DIFF_MAX {
                    String::new()
                } else {
                    d
                }
            } else {
                String::new()
            };
            let (added, deleted) = stats.get(path).copied().unwrap_or((None, None));
            files.push(json!({ "path": path, "status": code, "added": added, "deleted": deleted, "diff": diff }));
        }
    }
    Ok(json!({
        "repo": root.display().to_string(),
        "hash": full,
        "parent": parent,
        "author": author,
        "time": time.trim().parse::<i64>().unwrap_or(0),
        "message": message.trim_end(),
        "files": files,
    }))
}

/// Size limit for git.blob (same as fs.read's text limit): larger files fall back to the hunk-only diff
const BLOB_MAX: u64 = 1024 * 1024;

/// A file's full content at `rev` ("HEAD", a commit hash, a hash + "^" for its first parent, or a hidden checkpoint ref).
/// A path missing at that revision (added / deleted files, or a root commit's parent) gives exists=false
pub fn blob(cwd: &str, path: &str, rev: &str) -> Result<Value> {
    check_paths(&[path.to_string()])?;
    let hash = rev.strip_suffix('^').unwrap_or(rev);
    let is_hash = hash.len() >= 4 && hash.len() <= 64 && hash.bytes().all(|c| c.is_ascii_hexdigit());
    if rev != "HEAD" && !is_hash && !is_valid_checkpoint_ref(rev) {
        return Err(invalid_commit(rev));
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    // Backslashes from Windows paths aren't separators in a tree path, while Unix filenames can contain literal `\`
    let norm_path = if cfg!(windows) { path.replace('\\', "/") } else { path.to_string() };
    let spec = format!("{rev}:{norm_path}");
    let Some(oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &spec]).ok().map(|s| s.trim().to_string()) else {
        return Ok(json!({ "exists": false, "binary": false, "tooLarge": false, "notUtf8": false }));
    };
    let size: u64 = git_ok(&root, &["cat-file", "-s", &oid])?.trim().parse().unwrap_or(0);
    if size > BLOB_MAX {
        return Ok(json!({ "exists": true, "binary": false, "tooLarge": true, "notUtf8": false, "size": size }));
    }
    let out = git(&root, &["cat-file", "blob", &oid])?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let b = out.stdout;
    if b.iter().take(8000).any(|&c| c == 0) {
        return Ok(json!({ "exists": true, "binary": true, "tooLarge": false, "notUtf8": false, "size": size }));
    }
    let (text, not_utf8) = match String::from_utf8(b) {
        Ok(s) => (s, false),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
    };
    Ok(json!({ "exists": true, "text": text, "binary": false, "tooLarge": false, "notUtf8": not_utf8, "size": size }))
}

fn is_symlink_or_reparse(m: &std::fs::Metadata) -> bool {
    if m.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn remove_file_readonly_retry(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(m) = std::fs::symlink_metadata(p) {
                let mut perms = m.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(p, perms);
                    return std::fs::remove_file(p);
                }
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// Split path lists by both item count and byte length so git never hits Windows CreateProcess command-line limits
fn chunk_paths<'a>(paths: &'a [&'a str]) -> Vec<&'a [&'a str]> {
    const MAX_COUNT: usize = 200;
    const MAX_BYTES: usize = 16_000;
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut bytes = 0usize;
    for (i, p) in paths.iter().enumerate() {
        let cost = p.len() + 3;
        if i > start && (i - start >= MAX_COUNT || bytes + cost > MAX_BYTES) {
            chunks.push(&paths[start..i]);
            start = i;
            bytes = 0;
        }
        bytes += cost;
    }
    if start < paths.len() {
        chunks.push(&paths[start..]);
    }
    chunks
}

/// Discard changes: tracked files are restored to HEAD, new files are deleted and emptied untracked dirs are pruned
pub fn discard(cwd: &str, paths: &[String]) -> Result<()> {
    check_paths(paths)?;
    let mut seen = HashSet::new();
    let mut norm_paths = Vec::with_capacity(paths.len());
    for raw in paths {
        let p = if cfg!(windows) { raw.replace('\\', "/") } else { raw.to_string() };
        let p = p.trim_end_matches('/').to_string();
        if p.is_empty() {
            continue;
        }
        if p.split('/').any(|seg| seg == ".git") {
            return Err(invalid_path(raw));
        }
        if seen.insert(p.clone()) {
            norm_paths.push(p);
        }
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    if norm_paths.is_empty() {
        return Ok(());
    }
    let lit_paths: Vec<String> = norm_paths.iter().map(|p| literal_pathspec(p)).collect();
    let refs: Vec<&str> = lit_paths.iter().map(String::as_str).collect();
    let has_head = git(&root, &["rev-parse", "--verify", "-q", "HEAD"])?.status.success();

    let mut in_head = HashSet::new();
    if has_head {
        for chunk in chunk_paths(&refs) {
            let mut args = vec!["ls-tree", "-r", "--name-only", "-z", "HEAD", "--"];
            args.extend_from_slice(chunk);
            let out = git_ok(&root, &args)?;
            for item in out.split('\0').filter(|s| !s.is_empty()) {
                in_head.insert(item.to_string());
            }
        }
    }

    let mut tracked = HashSet::new();
    for chunk in chunk_paths(&refs) {
        let mut args = vec!["ls-files", "-z", "--"];
        args.extend_from_slice(chunk);
        let out = git_ok(&root, &args)?;
        for item in out.split('\0').filter(|s| !s.is_empty()) {
            tracked.insert(item.to_string());
        }
    }

    let mut restore_head: Vec<&str> = Vec::new();
    let mut unstage_new: Vec<&str> = Vec::new();
    let mut remove_disk: Vec<&str> = Vec::new();
    for (p, lit) in norm_paths.iter().zip(lit_paths.iter()) {
        if in_head.contains(p) {
            restore_head.push(lit.as_str());
        } else {
            if tracked.contains(p) {
                unstage_new.push(lit.as_str());
            }
            remove_disk.push(p.as_str());
        }
    }

    for chunk in chunk_paths(&unstage_new) {
        let mut args = vec!["rm", "--cached", "-f", "-q", "--"];
        args.extend_from_slice(chunk);
        git_ok(&root, &args)?;
    }

    let mut candidate_dirs: HashSet<String> = HashSet::new();
    for p in remove_disk {
        let segs: Vec<&str> = p.split('/').collect();
        let mut cur = root.clone();
        let mut symlink_parent = false;
        for seg in &segs[..segs.len().saturating_sub(1)] {
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if is_symlink_or_reparse(&m) => {
                    symlink_parent = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if symlink_parent {
            continue;
        }
        let full = root.join(p);
        if let Ok(m) = std::fs::symlink_metadata(&full) {
            if is_symlink_or_reparse(&m) {
                std::fs::remove_file(&full).or_else(|_| std::fs::remove_dir(&full))?;
            } else if m.is_file() {
                remove_file_readonly_retry(&full)?;
            }
        }
        let mut rel = p;
        while let Some(idx) = rel.rfind('/') {
            rel = &rel[..idx];
            if !rel.is_empty() {
                candidate_dirs.insert(rel.to_string());
            }
        }
    }

    let mut dirs_sorted: Vec<String> = candidate_dirs.into_iter().collect();
    dirs_sorted.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then_with(|| b.len().cmp(&a.len()))
    });
    for rel_dir in dirs_sorted {
        if rel_dir.is_empty() || rel_dir.split('/').any(|seg| seg == ".git") {
            continue;
        }
        let d = root.join(&rel_dir);
        if let Ok(m) = std::fs::symlink_metadata(&d) {
            if m.is_dir() && !is_symlink_or_reparse(&m) {
                let _ = std::fs::remove_dir(&d);
            }
        }
    }

    for chunk in chunk_paths(&restore_head) {
        let mut args = vec!["checkout", "HEAD", "--"];
        args.extend_from_slice(chunk);
        git_ok(&root, &args)?;
    }
    Ok(())
}

const WINDOWS_CMDLINE_MAX: usize = 32_767;

fn parse_git_version(raw: &str) -> Option<(u32, u32)> {
    let token = raw
        .split_whitespace()
        .find(|t| t.as_bytes().first().is_some_and(u8::is_ascii_digit))?;
    let mut parts = token.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}

fn supports_pathspec_from_file(cwd: &Path) -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        git_ok(cwd, &["--version"])
            .ok()
            .and_then(|s| parse_git_version(&s))
            .is_some_and(|v| v >= (2, 26))
    })
}

fn supports_merge_tree_write_tree(cwd: &Path) -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        git_ok(cwd, &["--version"])
            .ok()
            .and_then(|s| parse_git_version(&s))
            .is_some_and(|v| v >= (2, 38))
    })
}

fn nul_pathspec_payload(lit_pathspecs: &[&str]) -> Vec<u8> {
    let cap: usize = lit_pathspecs.iter().map(|p| p.len() + 1).sum();
    let mut out = Vec::with_capacity(cap);
    for p in lit_pathspecs {
        out.extend_from_slice(p.as_bytes());
        out.push(0);
    }
    out
}

fn estimate_cmdline_utf16(args: &[&str]) -> usize {
    // Headroom for `"git" -c core.quotepath=false ` and trailing NUL in Windows CreateProcessW.
    let mut total = 64usize;
    for arg in args {
        total = total.saturating_add(
            arg.encode_utf16()
                .count()
                .saturating_add(arg.bytes().filter(|&b| b == b'"' || b == b'\\').count())
                .saturating_add(3),
        );
    }
    total
}

fn check_commit_cmdline_limits(add_args: Option<&[&str]>, commit_args: &[&str], limit: usize) -> Result<()> {
    let add_over = add_args.is_some_and(|args| estimate_cmdline_utf16(args) > limit);
    let commit_over = estimate_cmdline_utf16(commit_args) > limit;
    if add_over || commit_over {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.tooManyFilesForCmdline",
            "Too many files selected for this Git version's command-line length limit; commit in smaller batches or upgrade Git",
        )
        .into());
    }
    Ok(())
}

/// Generate a process-unique temporary index path inside `tmp_dir`.
fn next_tmp_index_path(tmp_dir: &Path, kind: &str) -> std::path::PathBuf {
    static TMP_INDEX_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TMP_INDEX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tmp_dir.join(format!("yi-index-{kind}-{}-{seq}.tmp", std::process::id()))
}

fn normalize_index_key(path: &str) -> String {
    let p = if cfg!(windows) { path.replace('\\', "/") } else { path.to_string() };
    p.trim_start_matches("./").trim_end_matches('/').to_string()
}

struct IndexLockGuard(std::path::PathBuf);

impl Drop for IndexLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Acquire Git's `index.lock` protocol lock file (`<real_index>.lock`) with short backoff.
fn acquire_index_lock(real_index: &Path) -> Result<IndexLockGuard> {
    let mut lock_os = real_index.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_os);
    for attempt in 0..10 {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(f) => {
                drop(f);
                return Ok(IndexLockGuard(lock_path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 9 => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                return Err(AppError::coded(
                    error_codes::BUSY,
                    "git.indexLockFailed",
                    format!("Unable to lock git index ({}): {e}", lock_path.display()),
                )
                .param("path", lock_path.display().to_string())
                .param("cause", e.to_string())
                .into());
            }
        }
    }
    unreachable!()
}

fn retry_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    for delay_ms in [10u64, 20, 40, 80, 160] {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32) => {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            Err(e) => return Err(e),
        }
    }
    std::fs::rename(from, to)
}

type IndexEntries = std::collections::BTreeMap<String, Vec<(String, String, String)>>;

fn read_index_entries(root: &Path, index_path: &Path, lit_refs: &[&str]) -> Result<IndexEntries> {
    let mut map: IndexEntries = std::collections::BTreeMap::new();
    if lit_refs.is_empty() || !index_path.is_file() {
        return Ok(map);
    }
    let index_str = index_path.to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", index_str.as_str())];
    for chunk in chunk_paths(lit_refs) {
        let mut args = vec!["ls-files", "-s", "-z", "--"];
        args.extend_from_slice(chunk);
        let out = git_env(root, &args, &idx_env)?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        for rec in out.stdout.split(|&b| b == 0) {
            if rec.is_empty() {
                continue;
            }
            let Some(tab) = rec.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let meta = std::str::from_utf8(&rec[..tab]).unwrap_or("");
            let mut parts = meta.split_whitespace();
            let (Some(mode), Some(oid), Some(stage)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let raw_path = String::from_utf8_lossy(&rec[tab + 1..]);
            let key = normalize_index_key(&raw_path);
            map.entry(key)
                .or_default()
                .push((mode.to_string(), oid.to_string(), stage.to_string()));
        }
    }
    Ok(map)
}

/// Copy a git index file while preserving its mtime so Git's racy-git check
/// (`entry.mtime >= index.mtime`) remains active on the temporary index.
fn copy_index_preserving_mtime(src: &Path, dst: &Path) -> Result<()> {
    let mtime = std::fs::metadata(src).and_then(|m| m.modified()).ok();
    std::fs::copy(src, dst)?;
    if let Some(t) = mtime {
        if let Ok(f) = std::fs::File::options().write(true).open(dst) {
            let _ = f.set_modified(t);
        }
    }
    Ok(())
}

fn sync_real_index_after_commit(
    root: &Path,
    real_index: &Path,
    tmp_dir: &Path,
    paths: &[String],
    lit_refs: &[&str],
    pre_entries: &IndexEntries,
    use_from_file: bool,
) -> Result<()> {
    let _lock = acquire_index_lock(real_index)?;
    let post_entries = read_index_entries(root, real_index, lit_refs)?;
    // Preserve any committed path whose real-index entries changed concurrently while hooks ran.
    let mut unchanged_lits: Vec<&str> = Vec::new();
    for (raw_path, &lit) in paths.iter().zip(lit_refs.iter()) {
        let key = normalize_index_key(raw_path);
        if post_entries.get(&key) == pre_entries.get(&key) {
            unchanged_lits.push(lit);
        }
    }
    if unchanged_lits.is_empty() {
        return Ok(());
    }
    struct SyncGuard(std::path::PathBuf);
    impl Drop for SyncGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let tmp_sync = next_tmp_index_path(tmp_dir, "sync");
    let _sync_guard = SyncGuard(tmp_sync.clone());
    if real_index.is_file() {
        copy_index_preserving_mtime(real_index, &tmp_sync)?;
    } else {
        let _ = std::fs::remove_file(&tmp_sync);
    }
    let tmp_sync_str = tmp_sync.to_string_lossy().into_owned();
    let sync_env = [("GIT_INDEX_FILE", tmp_sync_str.as_str())];
    if use_from_file {
        let payload = nul_pathspec_payload(&unchanged_lits);
        git_stdin_ok(
            root,
            &["reset", "-q", "HEAD", "--pathspec-from-file=-", "--pathspec-file-nul"],
            &sync_env,
            &payload,
        )?;
    } else {
        for chunk in chunk_paths(&unchanged_lits) {
            let mut reset_args = vec!["reset", "-q", "HEAD", "--"];
            reset_args.extend_from_slice(chunk);
            git_env_ok(root, &reset_args, &sync_env)?;
        }
    }
    if tmp_sync.is_file() {
        retry_rename(&tmp_sync, real_index)?;
    }
    Ok(())
}

/// Commit only the selected files (leaving everything else in the index alone)
pub fn commit(cwd: &str, paths: &[String], message: &str) -> Result<Value> {
    commit_with_options(
        cwd,
        paths,
        message,
        None,
        if cfg!(windows) { Some(WINDOWS_CMDLINE_MAX) } else { None },
    )
}

fn commit_with_options(
    cwd: &str,
    paths: &[String],
    message: &str,
    force_pathspec_from_file: Option<bool>,
    fallback_cmdline_limit: Option<usize>,
) -> Result<Value> {
    check_paths(paths)?;
    if paths.is_empty() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.noFilesSelected",
            "No files selected",
        )
        .into());
    }
    let msg = message.trim();
    if msg.is_empty() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.emptyCommitMessage",
            "Commit message cannot be empty",
        )
        .into());
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let lit_paths: Vec<String> = paths.iter().map(|p| literal_pathspec(p)).collect();
    let lit_refs: Vec<&str> = lit_paths.iter().map(String::as_str).collect();
    let mut to_add: Vec<&str> = Vec::new();
    for (p, lit) in paths.iter().zip(lit_refs.iter().copied()) {
        // Staged deletions and rename `oldPath` entries are already removed from both disk and the index;
        // passing them to `git add -A -- <path>` fails with `did not match any files`.
        let exists = std::fs::symlink_metadata(root.join(p)).is_ok();
        let in_index = !exists && git(&root, &["ls-files", "--error-unmatch", "--", lit])?.status.success();
        if exists || in_index {
            to_add.push(lit);
        }
    }
    let use_from_file = force_pathspec_from_file.unwrap_or_else(|| supports_pathspec_from_file(&root));
    if !use_from_file {
        let add_args = if to_add.is_empty() {
            None
        } else {
            let mut args = vec!["add", "-A", "--"];
            args.extend_from_slice(&to_add);
            Some(args)
        };
        let mut commit_args = vec!["commit", "-m", msg, "--"];
        commit_args.extend_from_slice(&lit_refs);
        if let Some(limit) = fallback_cmdline_limit {
            check_commit_cmdline_limits(add_args.as_deref(), &commit_args, limit)?;
        }
    }

    let idx_rel = git_ok(&root, &["rev-parse", "--git-path", "index"])?;
    let idx_rel = idx_rel.trim_end_matches(&['\r', '\n'][..]);
    let real_index = {
        let p = Path::new(idx_rel);
        if p.is_absolute() { p.to_path_buf() } else { root.join(p) }
    };
    let tmp_dir = real_index.parent().unwrap_or(&root);
    std::fs::create_dir_all(tmp_dir)?;
    let tmp_index = next_tmp_index_path(tmp_dir, "commit");
    struct TmpIndexGuard(std::path::PathBuf);
    impl Drop for TmpIndexGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _tmp_guard = TmpIndexGuard(tmp_index.clone());
    if real_index.is_file() {
        copy_index_preserving_mtime(&real_index, &tmp_index)?;
    } else {
        let _ = std::fs::remove_file(&tmp_index);
    }
    let pre_entries = read_index_entries(&root, &tmp_index, &lit_refs)?;
    let tmp_index_str = tmp_index.to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", tmp_index_str.as_str())];

    if use_from_file {
        if !to_add.is_empty() {
            let payload = nul_pathspec_payload(&to_add);
            git_stdin_ok(
                &root,
                &["add", "-A", "--pathspec-from-file=-", "--pathspec-file-nul"],
                &idx_env,
                &payload,
            )?;
        }
        let payload = nul_pathspec_payload(&lit_refs);
        let commit_out = git_stdin(
            &root,
            &["commit", "-m", msg, "--pathspec-from-file=-", "--pathspec-file-nul"],
            &idx_env,
            &payload,
        )?;
        if !commit_out.status.success() {
            let combined = combine_git_output(&commit_out);
            let summary = combined.lines().next().unwrap_or("git commit failed").trim().to_string();
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.commitHookFailed",
                if summary.is_empty() { "git commit failed".into() } else { summary },
            )
            .param("hookOutput", combined)
            .into());
        }
    } else {
        if !to_add.is_empty() {
            let mut add_args = vec!["add", "-A", "--"];
            add_args.extend_from_slice(&to_add);
            git_env_ok(&root, &add_args, &idx_env)?;
        }
        let mut commit_args = vec!["commit", "-m", msg, "--"];
        commit_args.extend_from_slice(&lit_refs);
        let commit_out = git_env(&root, &commit_args, &idx_env)?;
        if !commit_out.status.success() {
            let combined = combine_git_output(&commit_out);
            let summary = combined.lines().next().unwrap_or("git commit failed").trim().to_string();
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.commitHookFailed",
                if summary.is_empty() { "git commit failed".into() } else { summary },
            )
            .param("hookOutput", combined)
            .into());
        }
    }
    let head = git_ok(&root, &["rev-parse", "--short", "HEAD"])?;
    let commit_id = head.trim();
    if let Err(e) = sync_real_index_after_commit(&root, &real_index, tmp_dir, paths, &lit_refs, &pre_entries, use_from_file) {
        eprintln!("git commit created {commit_id} but real index sync failed: {e}");
        let mut res = json!({ "commit": commit_id, "indexSyncWarning": e.to_string() });
        if let Some(detail) = e.downcast_ref::<AppError>().and_then(|ae| ae.detail.clone()) {
            res["indexSyncWarningDetail"] = json!(detail);
        }
        return Ok(res);
    }
    Ok(json!({ "commit": commit_id }))
}

/// Where new worktrees go (`DaemonSettings::worktree_root`, default `~/.yi-console/worktrees`)
pub fn worktree_root(settings: &yi_proto::DaemonSettings) -> std::path::PathBuf {
    match settings.worktree_root.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => crate::paths::expand(p),
        None => crate::paths::base_dir().join("worktrees"),
    }
}

fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Process-wide lock serializing `git branch -m` writes to shared `.git/config` across worktrees
static GIT_BRANCH_RENAME_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Prefix used exclusively for temporary placeholder worktree branches before auto/AI naming
pub const TEMPORARY_BRANCH_PREFIX: &str = "tmp";

/// Character cap for user-configured custom naming prompt rules
pub const MAX_CUSTOM_NAMING_PROMPT_CHARS: usize = 1_000;

/// Built-in default rules for first-turn AI session title naming
pub const DEFAULT_SESSION_NAMING_PROMPT: &str =
    "Write a concise session title (<= 40 characters, max 80) in the user's language summarizing the core task or question, without filler words or trailing punctuation.";

/// Built-in default rules for AI worktree branch naming (Conventional Branch format)
pub const DEFAULT_WORKTREE_NAMING_PROMPT: &str =
    "Use Conventional Branch format \"<type>/<slug>\" where <type> is one of feat, fix, refactor, docs, chore, perf, test (feat for new features, fix for bug fixes or troubleshooting, refactor for cleanup or optimization, docs for documentation, chore for maintenance/build/deps), and <slug> is 2 to 5 concise lowercase English kebab-case words summarizing the task (e.g. feat/custom-naming-prompt, fix/login-timeout).";

/// Effective directory / placeholder codename style (`None` -> `Nature`)
pub fn effective_worktree_codename_style(settings: &yi_proto::DaemonSettings) -> yi_proto::WorktreeCodenameStyle {
    settings.worktree_codename_style.unwrap_or_default()
}

/// Effective automatic worktree branch naming mode (`worktree_naming_mode` wins; falls back to legacy `worktree_auto_rename`)
pub fn effective_worktree_naming_mode(settings: &yi_proto::DaemonSettings) -> yi_proto::WorktreeNamingMode {
    if let Some(mode) = settings.worktree_naming_mode {
        return mode;
    }
    if settings.worktree_auto_rename == Some(false) {
        yi_proto::WorktreeNamingMode::Off
    } else {
        yi_proto::WorktreeNamingMode::Mcp
    }
}

/// Whether untitled sessions should be auto-named on the first turn via MCP (`session.rename`)
pub fn effective_session_auto_rename(settings: &yi_proto::DaemonSettings) -> bool {
    settings.session_auto_rename.unwrap_or(true)
}

/// Whether the AI may rename its own session title via MCP (`session.rename`)
pub fn effective_allow_ai_session_rename(settings: &yi_proto::DaemonSettings) -> bool {
    settings.allow_ai_session_rename.unwrap_or(true)
}

/// Whether the AI may rename its own managed worktree branch via MCP (`worktree.rename`)
pub fn effective_allow_ai_worktree_rename(settings: &yi_proto::DaemonSettings) -> bool {
    settings
        .allow_ai_worktree_rename
        .or(settings.allow_ai_session_rename)
        .unwrap_or(true)
}

fn escape_ascii_tag_ci(input: &str, needle: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(needle) {
        let start = pos + rel;
        out.push_str(&input[pos..start]);
        out.push_str(replacement);
        pos = start + needle.len();
    }
    out.push_str(&input[pos..]);
    out
}

fn escape_naming_wrapper_tags(input: &str) -> String {
    let step1 = escape_ascii_tag_ci(input, "</yi-session-naming>", "&lt;/yi-session-naming&gt;");
    escape_ascii_tag_ci(&step1, "<yi-session-naming>", "&lt;yi-session-naming&gt;")
}

fn effective_custom_prompt(raw: Option<&str>, default_prompt: &str) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => {
            let escaped = escape_naming_wrapper_tags(custom);
            let truncated: String = escaped.chars().take(MAX_CUSTOM_NAMING_PROMPT_CHARS).collect();
            let clean = truncated.trim();
            if clean.is_empty() {
                default_prompt.to_string()
            } else {
                clean.to_string()
            }
        }
        None => default_prompt.to_string(),
    }
}

/// True when the user configured a non-empty custom worktree branch naming prompt
pub fn has_custom_worktree_naming_prompt(settings: &yi_proto::DaemonSettings) -> bool {
    settings
        .worktree_naming_prompt
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

/// Effective session title naming rules (user custom prompt or built-in default)
pub fn effective_session_naming_prompt(settings: &yi_proto::DaemonSettings) -> String {
    effective_custom_prompt(settings.session_naming_prompt.as_deref(), DEFAULT_SESSION_NAMING_PROMPT)
}

/// Effective worktree branch naming rules (user custom prompt or built-in Conventional Branch default)
pub fn effective_worktree_naming_prompt(settings: &yi_proto::DaemonSettings) -> String {
    effective_custom_prompt(settings.worktree_naming_prompt.as_deref(), DEFAULT_WORKTREE_NAMING_PROMPT)
}

/// Format a temporary placeholder worktree branch (`tmp/<codename>`)
pub fn format_temporary_worktree_branch(codename: &str) -> String {
    let clean = codename.trim().trim_matches('/');
    if clean.is_empty() {
        TEMPORARY_BRANCH_PREFIX.to_string()
    } else if clean.starts_with(&format!("{TEMPORARY_BRANCH_PREFIX}/")) {
        clean.to_string()
    } else {
        format!("{TEMPORARY_BRANCH_PREFIX}/{clean}")
    }
}

const NATURE_ADJS: &[&str] = &[
    "amber", "azure", "birch", "brisk", "calm", "cedar", "clear", "cobalt", "coral", "crisp",
    "dawn", "ember", "fern", "flint", "frost", "golden", "harbor", "hazel", "ivory", "jade",
    "linden", "lunar", "maple", "misty", "moss", "noble", "olive", "opal", "pine", "quiet",
    "river", "sage", "silver", "slate", "solar", "swift", "tidal", "timber", "velvet", "wild",
];

const NATURE_NOUNS: &[&str] = &[
    "badger", "brook", "canyon", "comet", "crane", "creek", "delta", "eagle", "falcon", "finch",
    "fjord", "fox", "grove", "hawk", "heron", "island", "jay", "kestrel", "lagoon", "lark",
    "lynx", "meadow", "orca", "osprey", "otter", "owl", "peak", "pebble", "plover", "puma",
    "raven", "reef", "ridge", "robin", "sparrow", "spruce", "stone", "summit", "swift", "wren",
];

const CITY_NAMES: &[&str] = &[
    "kyoto", "osaka", "tokyo", "zurich", "vienna", "prague", "lisbon", "porto", "seoul", "taipei",
    "oslo", "bergen", "dublin", "galway", "lyon", "nice", "milan", "turin", "verona", "naples",
    "venice", "munich", "berlin", "hamburg", "bremen", "basel", "bern", "geneva", "ghent", "bruges",
    "utrecht", "delft", "leiden", "aarhus", "malmo", "lund", "turku", "tallinn", "riga", "vilnius",
    "krakow", "gdansk", "warsaw", "brno", "graz", "salzburg", "innsbruck", "bilbao", "seville", "granada",
    "valencia", "malaga", "athens", "rhodes", "sofia", "zagreb", "split", "kobe", "nara", "sendai",
    "sapporo", "nagoya", "fukuoka", "suzhou", "hangzhou", "chengdu", "xiamen", "qingdao", "nanjing", "dalian",
    "sydney", "perth", "hobart", "darwin", "ottawa", "quebec", "halifax", "austin", "seattle", "denver",
    "boston", "miami",
];

/// Compute the per-repository worktree container directory `<root>/<repo_name>-<hash8>`
pub(crate) fn worktree_repo_dir(root: &Path, repo: &Path) -> std::path::PathBuf {
    let repo_name = repo
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".into());
    let repo_name: String = repo_name
        .chars()
        .map(|c| if c.is_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    let hash = format!("{:x}", md5::compute(repo.to_string_lossy().as_bytes()));
    root.join(format!("{repo_name}-{}", &hash[..8]))
}

fn existing_worktree_folders(repo_dir: &Path) -> HashSet<String> {
    let Ok(entries) = std::fs::read_dir(repo_dir) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_ascii_lowercase()))
        .collect()
}

/// Pick a collision-free readable codename (directory + temporary placeholder slug) for a repository worktree
pub fn pick_worktree_codename(
    root: &Path,
    cwd: &str,
    seed_id: &str,
    style: yi_proto::WorktreeCodenameStyle,
) -> String {
    let dir_input = crate::paths::expand(cwd);
    let repo = main_repo_root(&dir_input).or_else(|| repo_root(&dir_input));
    let used_dirs = repo
        .as_deref()
        .map(|r| existing_worktree_folders(&worktree_repo_dir(root, r)))
        .unwrap_or_default();
    let used_branches: HashSet<String> = repo
        .as_deref()
        .and_then(|r| list_local_branches(r).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.to_ascii_lowercase())
        .collect();

    let is_taken = |cand: &str| {
        if used_dirs.contains(&cand.to_ascii_lowercase()) {
            return true;
        }
        let branch = format_temporary_worktree_branch(cand).to_ascii_lowercase();
        let slash = format!("{branch}/");
        used_branches
            .iter()
            .any(|b| b == &branch || b.starts_with(&slash) || branch.starts_with(&format!("{b}/")))
    };

    let seed = if seed_id.trim().is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        seed_id.trim().to_string()
    };

    let fallback;
    match style {
        yi_proto::WorktreeCodenameStyle::ShortId => {
            let short_id: String = seed
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect::<String>()
                .to_ascii_lowercase();
            let base = if short_id.is_empty() {
                "s-wt".to_string()
            } else {
                format!("s-{short_id}")
            };
            if !is_taken(&base) {
                return base;
            }
            fallback = base;
        }
        yi_proto::WorktreeCodenameStyle::Nature => {
            let digest = md5::compute(seed.as_bytes()).0;
            let a0 = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize;
            let n0 = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) as usize;
            fallback = format!(
                "{}-{}",
                NATURE_ADJS[a0 % NATURE_ADJS.len()],
                NATURE_NOUNS[n0 % NATURE_NOUNS.len()]
            );
            for i in 0..128usize {
                let adj = NATURE_ADJS[(a0 + i) % NATURE_ADJS.len()];
                let noun = NATURE_NOUNS[(n0 + i + (i / NATURE_ADJS.len())) % NATURE_NOUNS.len()];
                let cand = format!("{adj}-{noun}");
                if !is_taken(&cand) {
                    return cand;
                }
            }
        }
        yi_proto::WorktreeCodenameStyle::City => {
            let digest = md5::compute(seed.as_bytes()).0;
            let c0 = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize;
            fallback = CITY_NAMES[c0 % CITY_NAMES.len()].to_string();
            for i in 0..CITY_NAMES.len() {
                let cand = CITY_NAMES[(c0 + i) % CITY_NAMES.len()];
                if !is_taken(cand) {
                    return cand.to_string();
                }
            }
        }
    }
    for n in 2..=100 {
        let cand = format!("{fallback}-{n}");
        if !is_taken(&cand) {
            return cand;
        }
    }
    let uniq = &uuid::Uuid::new_v4().simple().to_string()[..6];
    format!("{fallback}-{uniq}")
}

/// Convert an explicit branch name into a filesystem-safe, collision-free folder name matching `safe_name`
pub fn sanitize_worktree_folder_name(root: &Path, cwd: &str, raw: &str) -> Option<String> {
    let mut cleaned = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            cleaned.push(ch);
            last_dash = false;
        } else if !cleaned.is_empty() && !last_dash {
            cleaned.push('-');
            last_dash = true;
        }
    }
    let trimmed: String = cleaned
        .trim_matches(['-', '.'])
        .chars()
        .take(48)
        .collect::<String>()
        .trim_end_matches(['-', '.'])
        .to_string();
    if !safe_name(&trimmed) {
        return None;
    }
    let dir_input = crate::paths::expand(cwd);
    let used_dirs = main_repo_root(&dir_input)
        .or_else(|| repo_root(&dir_input))
        .map(|r| existing_worktree_folders(&worktree_repo_dir(root, &r)))
        .unwrap_or_default();
    if !used_dirs.contains(&trimmed.to_ascii_lowercase()) {
        return Some(trimmed);
    }
    for n in 2..=100 {
        let cand = format!("{trimmed}-{n}");
        if safe_name(&cand) && !used_dirs.contains(&cand.to_ascii_lowercase()) {
            return Some(cand);
        }
    }
    None
}

fn is_cjk_char(c: char) -> bool {
    matches!(c, '\u{4e00}'..='\u{9fff}' | '\u{3040}'..='\u{30ff}' | '\u{ac00}'..='\u{d7af}')
}

fn join_slug_tokens(tokens: &[String], max_tokens: usize, max_len: usize) -> Option<String> {
    let mut out = String::new();
    for tok in tokens.iter().take(max_tokens) {
        if out.is_empty() {
            if tok.len() > max_len {
                out.push_str(&tok[..max_len]);
                break;
            }
            out.push_str(tok);
        } else if out.len() + 1 + tok.len() <= max_len {
            out.push('-');
            out.push_str(tok);
        } else {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    (out.len() >= 3).then_some(out)
}

/// Normalize free text into a concise lowercase ASCII kebab-case slug
pub fn sanitize_branch_slug(raw: &str) -> Option<String> {
    const FILLERS: &[&str] = &[
        "a", "an", "the", "in", "on", "at", "to", "for", "of", "by", "with", "and", "or", "is",
        "are", "be", "this", "that", "it", "when", "after", "before", "from", "into", "please",
        "can", "you", "help", "me", "my", "our", "we", "i",
    ];
    const STOP_SINGLE: &[&str] = &[
        "the", "fix", "feat", "add", "test", "tests", "new", "ok", "hi", "hello", "ai", "pr",
        "help", "please", "update", "check", "bug", "code", "file", "files", "issue",
    ];

    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))?;
    let mut tokens: Vec<String> = Vec::new();
    for word in line.split_whitespace() {
        let low_raw = word.trim_matches(|c: char| "`'\"()[]{}<>,:;!?".contains(c));
        if low_raw.starts_with("http://") || low_raw.starts_with("https://") {
            continue;
        }
        let mut cur = String::new();
        for ch in low_raw.chars() {
            if ch.is_ascii_alphanumeric() {
                cur.push(ch.to_ascii_lowercase());
            } else if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            tokens.push(cur);
        }
    }
    if tokens.len() > 3 {
        let filtered: Vec<String> = tokens
            .iter()
            .filter(|t| !FILLERS.contains(&t.as_str()))
            .cloned()
            .collect();
        if filtered.len() >= 2 {
            tokens = filtered;
        }
    }
    let slug = join_slug_tokens(&tokens, 5, 36)?;
    if !slug.contains('-') && STOP_SINGLE.contains(&slug.as_str()) {
        return None;
    }
    Some(slug)
}

/// Deterministic semantic branch extraction from an initial prompt or session title (e.g. `fix/login-timeout`, `feat/add-oauth`)
pub fn derive_semantic_branch(text: &str) -> Option<String> {
    const CANONICAL_PREFIXES: &[&str] = &["fix", "feat", "refactor", "docs", "chore", "perf", "test"];
    const FIX_VERBS: &[&str] = &[
        "bugfix", "hotfix", "debug", "resolve", "patch", "repair", "investigate", "troubleshoot",
    ];
    const FEAT_VERBS: &[&str] = &[
        "add", "implement", "support", "create", "introduce", "enable", "build",
    ];
    const REFACTOR_VERBS: &[&str] = &[
        "cleanup", "clean", "optimize", "improve", "simplify", "restructure", "rewrite",
    ];
    const DOCS_VERBS: &[&str] = &["doc", "document", "readme"];
    const FIX_SYMPTOMS: &[&str] = &[
        "crash", "bug", "error", "exception", "panic", "broken", "regression",
    ];

    let base = sanitize_branch_slug(text)?;
    let parts: Vec<&str> = base.split('-').collect();
    if parts.is_empty() {
        return None;
    }
    let first = parts[0];
    if parts.len() >= 2 && CANONICAL_PREFIXES.contains(&first) {
        let rest: Vec<String> = parts[1..].iter().map(|s| (*s).to_string()).collect();
        if let Some(slug) = join_slug_tokens(&rest, 5, 36) {
            return Some(format!("{first}/{slug}"));
        }
    }
    if parts.len() >= 2 {
        let mapped = if FIX_VERBS.contains(&first) {
            Some("fix")
        } else if FEAT_VERBS.contains(&first) {
            Some("feat")
        } else if REFACTOR_VERBS.contains(&first) {
            Some("refactor")
        } else if DOCS_VERBS.contains(&first) {
            Some("docs")
        } else {
            None
        };
        if let Some(act) = mapped {
            let rest_slice = if parts.get(1) == Some(&act) { &parts[2..] } else { &parts[1..] };
            let rest: Vec<String> = rest_slice.iter().map(|s| (*s).to_string()).collect();
            if let Some(slug) = join_slug_tokens(&rest, 5, 36) {
                return Some(format!("{act}/{slug}"));
            }
        }
    }
    if parts.iter().any(|p| FIX_SYMPTOMS.contains(p)) && base != "fix" {
        return Some(format!("fix/{base}"));
    }
    Some(base)
}

/// True when the prompt/title is primarily non-CJK and yielded an informative semantic branch without needing an LLM call
pub fn is_strong_ascii_branch(source: &str, branch: &str) -> bool {
    let cjk_count = source.chars().filter(|&c| is_cjk_char(c)).count();
    if cjk_count >= 2 {
        return false;
    }
    branch.contains('/') || branch.contains('-') || branch.len() >= 6
}

/// Parse and sanitize a generated or MCP-provided branch name (preserving semantic prefixes such as `feat/xxx`, `fix/xxx`, or custom team prefixes)
pub fn parse_generated_branch_name(raw: &str) -> Option<String> {
    const STOP_SINGLE: &[&str] = &[
        "the", "fix", "feat", "refactor", "docs", "chore", "perf", "add", "test", "tests", "new",
        "ok", "hi", "hello", "ai", "pr", "help", "please", "update", "check", "bug", "code",
        "file", "files", "issue", "tmp", "branch",
    ];

    let candidate = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .last()?;
    let cleaned = candidate
        .trim_matches(|c: char| "`'\"()[]{}.,:;!?".contains(c))
        .trim();
    if cleaned.is_empty()
        || cleaned.starts_with(['/', '\\'])
        || cleaned.ends_with(['/', '\\'])
        || cleaned.contains("..")
        || cleaned.contains("@{")
    {
        return None;
    }

    let mut segments: Vec<String> = Vec::new();
    for seg in cleaned.split(['/', '\\']) {
        let seg = seg.trim();
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        let mut out = String::new();
        let mut last_dash = false;
        for ch in seg.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.') {
                out.push(ch);
                last_dash = false;
            } else if ch == '-' || ch.is_whitespace() || !ch.is_ascii() || ch.is_ascii_punctuation() {
                if !out.is_empty() && !last_dash {
                    out.push('-');
                    last_dash = true;
                }
            }
        }
        let trimmed = out.trim_matches(['-', '.']);
        if trimmed.is_empty() || trimmed.to_ascii_lowercase().ends_with(".lock") {
            return None;
        }
        segments.push(trimmed.to_string());
        if segments.len() > 4 {
            return None;
        }
    }
    if segments.is_empty() {
        return None;
    }
    let mut joined = segments.join("/");
    if joined.len() > 80 {
        joined.truncate(80);
        joined = joined.trim_end_matches(['-', '.', '/']).to_string();
    }
    if joined.is_empty()
        || joined.starts_with('-')
        || joined.eq_ignore_ascii_case("head")
        || !is_safe_ref_token(&joined)
    {
        return None;
    }
    // Re-validate segments after truncation (e.g. 80-char cut landing on `.lock` or empty/dot segment)
    for seg in joined.split('/') {
        let trimmed = seg.trim_matches(['-', '.']);
        if seg.is_empty()
            || trimmed.is_empty()
            || seg == "."
            || seg == ".."
            || seg.to_ascii_lowercase().ends_with(".lock")
        {
            return None;
        }
    }
    if !joined.contains('/') && !joined.contains('-') {
        let low = joined.to_ascii_lowercase();
        if low.len() < 3 || STOP_SINGLE.contains(&low.as_str()) {
            return None;
        }
    } else if joined.contains('/') {
        let last = joined.rsplit('/').next().unwrap_or("");
        if last.is_empty() || joined.len() < 4 {
            return None;
        }
    }
    Some(joined)
}

/// Read the checked-out short branch name for `cwd`, or None when detached / not a git repo
pub fn current_branch(cwd: &Path) -> Option<String> {
    let root = repo_root(cwd)?;
    git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// True when the checked-out branch in `cwd` tracks a remote upstream branch
pub fn has_upstream(cwd: &Path) -> bool {
    let Some(root) = repo_root(cwd) else {
        return false;
    };
    git(&root, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .is_ok_and(|o| o.status.success())
}

fn list_local_branches(repo: &Path) -> Result<Vec<String>> {
    let out = git_ok(repo, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}

fn resolve_available_branch_name_excluding(
    repo: &Path,
    desired: &str,
    exclude_exact: Option<&str>,
) -> Result<String> {
    let all = list_local_branches(repo)?;
    let existing: HashSet<String> = all
        .into_iter()
        .filter(|b| exclude_exact != Some(b.as_str()))
        .map(|b| b.to_ascii_lowercase())
        .collect();
    let mut blocked = existing.clone();
    for br in &existing {
        let segs: Vec<&str> = br.split('/').collect();
        for idx in 1..segs.len() {
            blocked.insert(segs[..idx].join("/"));
        }
    }
    let segs: Vec<&str> = desired.split('/').collect();
    let blocked_by_parent = (1..segs.len()).any(|idx| existing.contains(&segs[..idx].join("/").to_ascii_lowercase()));
    let base = if blocked_by_parent { segs.join("-") } else { desired.to_string() };
    if !blocked.contains(&base.to_ascii_lowercase()) {
        return Ok(base);
    }
    for n in 2..=100 {
        let cand = format!("{base}-{n}");
        if !blocked.contains(&cand.to_ascii_lowercase()) {
            return Ok(cand);
        }
    }
    Err(AppError::coded(
        error_codes::CONFLICT,
        "git.noAvailableBranchName",
        format!("Could not find an available branch name for: {desired}"),
    )
    .param("name", desired)
    .into())
}

/// Pick `desired` if unused (and free of slash-ref hierarchy conflicts), else append `-2`..`-100`
pub fn resolve_available_branch_name(repo: &Path, desired: &str) -> Result<String> {
    resolve_available_branch_name_excluding(repo, desired, None)
}

/// Rename a local branch via `git branch -m` (optionally resolving collisions for background auto-renames)
pub fn rename_branch(
    cwd: &str,
    old_branch: Option<&str>,
    new_branch: &str,
    resolve_collision: bool,
) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let new_branch = new_branch.trim();
    if new_branch.is_empty()
        || new_branch.starts_with('-')
        || git_ok(&root, &["check-ref-format", "--branch", new_branch]).is_err()
    {
        return Err(invalid_branch_name(new_branch));
    }
    let old = match old_branch.map(str::trim).filter(|s| !s.is_empty()) {
        Some(o) => {
            if o.starts_with('-') {
                return Err(invalid_branch_name(o));
            }
            if !git(&root, &["show-ref", "--verify", "-q", &format!("refs/heads/{o}")])
                .is_ok_and(|out| out.status.success())
            {
                return Err(branch_not_found(o));
            }
            o.to_string()
        }
        None => current_branch(&root).ok_or_else(|| {
            AppError::coded(
                error_codes::CONFLICT,
                "git.detachedHeadRename",
                "HEAD is detached; cannot rename branch",
            )
        })?,
    };
    if old == new_branch {
        return Ok(json!({ "oldBranch": old, "branch": new_branch, "changed": false }));
    }

    let _guard = GIT_BRANCH_RENAME_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let target = if resolve_collision {
        resolve_available_branch_name_excluding(&root, new_branch, Some(&old))?
    } else {
        let branches = list_local_branches(&root)?;
        let others: Vec<&str> = branches
            .iter()
            .map(String::as_str)
            .filter(|b| *b != old)
            .collect();
        let new_low = new_branch.to_ascii_lowercase();
        let same_ci_self = old.eq_ignore_ascii_case(new_branch);
        if others
            .iter()
            .any(|b| *b == new_branch || (!same_ci_self && b.eq_ignore_ascii_case(new_branch)))
        {
            return Err(branch_already_exists(new_branch));
        }
        let new_slash = format!("{new_low}/");
        if others.iter().any(|b| {
            let b_low = b.to_ascii_lowercase();
            b_low.starts_with(&new_slash) || new_low.starts_with(&format!("{b_low}/"))
        }) {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.branchHierarchyConflict",
                format!("Branch name conflicts with an existing branch hierarchy: {new_branch}"),
            )
            .param("branch", new_branch)
            .into());
        }
        new_branch.to_string()
    };

    if let Err(err) = git_ok(&root, &["branch", "-m", "--", &old, &target]) {
        // Git can move the ref before failing on a locked `.git/config`; confirm actual ref state
        let old_exists = git(&root, &["show-ref", "--verify", "-q", &format!("refs/heads/{old}")])
            .is_ok_and(|o| o.status.success());
        let new_exists = git(&root, &["show-ref", "--verify", "-q", &format!("refs/heads/{target}")])
            .is_ok_and(|o| o.status.success());
        if old_exists || !new_exists {
            return Err(err);
        }
    }
    Ok(json!({ "oldBranch": old, "branch": target, "changed": true }))
}

/// Add a worktree for the repo at `cwd`: `<root>/<repo name>-<hash>/<name>` on a new branch (default `yi/<name>`)
/// from `base` (default HEAD). The hash keeps repos with the same name apart
pub fn worktree_add(root: &Path, cwd: &str, name: &str, branch: Option<&str>, base: Option<&str>) -> Result<Value> {
    worktree_add_with(root, cwd, name, branch, base, false, false)
}

/// Add a worktree either on a new branch (`existing_branch = false`) or checking out an existing local/remote branch (`existing_branch = true`),
/// optionally copying `.env*` and linking ignored dependencies (`prepare_env = true`).
pub fn worktree_add_with(
    root: &Path,
    cwd: &str,
    name: &str,
    branch: Option<&str>,
    base: Option<&str>,
    existing_branch: bool,
    prepare_env: bool,
) -> Result<Value> {
    if !safe_name(name) {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.invalidWorktreeName",
            format!("Worktree name may only contain letters, digits, dots, underscores, and hyphens: {name}"),
        )
        .param("name", name)
        .into());
    }
    let dir_input = crate::paths::expand(cwd);
    let repo = main_repo_root(&dir_input)
        .or_else(|| repo_root(&dir_input))
        .ok_or_else(not_git_repo)?;
    let dir = worktree_repo_dir(root, &repo).join(name);
    if dir.exists() {
        return Err(AppError::coded(
            error_codes::ALREADY_EXISTS,
            "git.worktreeDirAlreadyExists",
            format!("Worktree directory already exists: {}", dir.display()),
        )
        .param("path", dir.display().to_string())
        .into());
    }
    std::fs::create_dir_all(dir.parent().unwrap())?;
    let path = dir.to_string_lossy().to_string();

    let created_branch = if existing_branch {
        let raw_branch = branch
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "git.branchRequired",
                    "Branch name is required",
                )
            })?;
        if !is_safe_ref_token(raw_branch) {
            return Err(invalid_branch_name(raw_branch));
        }
        if git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{raw_branch}")])
            .is_ok_and(|o| o.status.success())
        {
            git_ok(&repo, &["worktree", "add", &path, raw_branch])?;
            raw_branch.to_string()
        } else if git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/remotes/{raw_branch}")])
            .is_ok_and(|o| o.status.success())
        {
            let local = raw_branch
                .split_once('/')
                .map(|(_, rest)| rest)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid_remote_branch(raw_branch))?;
            if git_ok(&repo, &["check-ref-format", "--branch", local]).is_err() {
                return Err(invalid_branch_name(local));
            }
            if git(&repo, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{local}")])
                .is_ok_and(|o| o.status.success())
            {
                git_ok(&repo, &["worktree", "add", &path, local])?;
            } else {
                git_ok(&repo, &["worktree", "add", "--track", "-b", local, &path, raw_branch])?;
            }
            local.to_string()
        } else {
            return Err(branch_not_found(raw_branch));
        }
    } else {
        let branch_name = branch
            .map(str::to_string)
            .unwrap_or_else(|| format_temporary_worktree_branch(name));
        let base_ref = base.unwrap_or("HEAD");
        if base_ref.starts_with('-') {
            return Err(invalid_base_ref(base_ref));
        }
        if branch_name.starts_with('-')
            || git_ok(&repo, &["check-ref-format", "--branch", &branch_name]).is_err()
        {
            return Err(invalid_branch_name(&branch_name));
        }
        if let Err(e) = git_ok(&repo, &["worktree", "add", "-b", &branch_name, &path, base_ref]) {
            if e.to_string().to_ascii_lowercase().contains("already exists") {
                return Err(branch_already_exists(&branch_name));
            }
            return Err(e);
        }
        branch_name
    };

    if prepare_env {
        prepare_worktree_env(&repo, &dir);
    }
    Ok(json!({ "path": path, "branch": created_branch, "repo": repo.to_string_lossy() }))
}

/// Unlink symlinked/junctioned dependency directories inside a worktree before removal so git never trips on them.
/// Includes both standard dependency dirs and any custom `sharedDirectories` from `.yi/worktree.yaml`.
fn unlink_worktree_deps(wt_dir: &Path) {
    let Ok(wt_canon) = wt_dir.canonicalize() else {
        return;
    };
    let mut rels: Vec<String> = ["node_modules", "app/node_modules", ".venv", "venv"]
        .into_iter()
        .map(str::to_string)
        .collect();
    for custom in crate::worktree_config::custom_shared_dirs(wt_dir) {
        if !rels.iter().any(|r| r == &custom) {
            rels.push(custom);
        }
    }
    for rel in rels {
        let trimmed = rel.trim_matches('/');
        if trimmed.is_empty() || trimmed.contains('\\') || Path::new(trimmed).is_absolute() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
            continue;
        }
        // Reject any intermediate symlink in ancestor components so we never unlink outside `wt_dir`.
        let mut cur = wt_dir.to_path_buf();
        let mut ancestor_ok = true;
        for seg in &parts[..parts.len().saturating_sub(1)] {
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
                _ => {
                    ancestor_ok = false;
                    break;
                }
            }
        }
        if !ancestor_ok {
            continue;
        }
        let p = wt_dir.join(trimmed);
        if let Some(parent) = p.parent() {
            let Ok(parent_canon) = parent.canonicalize() else {
                continue;
            };
            if !parent_canon.starts_with(&wt_canon) {
                continue;
            }
        }
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_dir(&p).or_else(|_| std::fs::remove_file(&p));
        } else if cfg!(windows) && meta.is_dir() {
            // On Windows, `cmd /C rmdir` or `fs::remove_dir` removes a directory junction without touching its target
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    let _ = std::fs::remove_dir(&p);
                }
            }
        }
    }
}

/// Validate that a worktree is eligible to be removed (and clean when `force == false`) BEFORE
/// stopping workspace terminals or running `scripts.archive`. Returns the resolved worktree path.
pub fn preflight_worktree_remove(
    root: &Path,
    cwd: Option<&str>,
    path: &str,
    force: bool,
) -> Result<String> {
    if let Some(repo_cwd) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        let dir_input = crate::paths::expand(repo_cwd);
        let _repo = repo_root(&dir_input).ok_or_else(not_git_repo)?;
        let listed = worktrees_with(repo_cwd, false)?;
        let req_canon_key = Path::new(path)
            .canonicalize()
            .ok()
            .map(|p| norm_path_key(&p.to_string_lossy()));
        let req_raw_key = norm_path_key(path);
        let entry = listed["worktrees"]
            .as_array()
            .and_then(|arr| {
                arr.iter().find(|w| {
                    let Some(wp) = w["path"].as_str() else { return false };
                    if norm_path_key(wp) == req_raw_key {
                        return true;
                    }
                    if let Some(ref ck) = req_canon_key {
                        let wp_canon = Path::new(wp)
                            .canonicalize()
                            .ok()
                            .map(|p| norm_path_key(&p.to_string_lossy()));
                        if wp_canon.as_deref() == Some(ck.as_str()) {
                            return true;
                        }
                    }
                    false
                })
            })
            .ok_or_else(|| worktree_not_found(path))?;
        if entry["isMain"].as_bool().unwrap_or(false) {
            return Err(AppError::forbidden(
                "git.cannotRemoveMainWorktree",
                "Cannot remove the main repository directory",
            )
            .into());
        }
        if entry["bare"].as_bool().unwrap_or(false) {
            return Err(AppError::forbidden(
                "git.cannotRemoveBareRepo",
                "Cannot remove a bare repository",
            )
            .into());
        }
        let wt_path = entry["path"]
            .as_str()
            .ok_or_else(|| AppError::i18n("git.invalidWorktreePath", "Invalid worktree path"))?
            .to_string();
        let prunable = entry["prunable"].as_bool().unwrap_or(false);
        if !force && !prunable && Path::new(&wt_path).is_dir() {
            let dirty = git_ok(Path::new(&wt_path), &["status", "--porcelain=v1", "-uall"])
                .unwrap_or_default();
            if !dirty.trim().is_empty() {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "git.worktreeDirty",
                    "Worktree contains modified or untracked files; use force to remove",
                )
                .into());
            }
        }
        return Ok(wt_path);
    }

    let dir = Path::new(path).canonicalize().map_err(|_| worktree_not_found(path))?;
    let root_canon = root.canonicalize().map_err(|_| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "git.worktreeRootNotFound",
            "Worktree root directory does not exist",
        )
    })?;
    if !dir.starts_with(&root_canon) || dir == root_canon {
        return Err(AppError::forbidden(
            "git.worktreeOutsideRoot",
            format!("Only worktrees inside the worktree root can be removed: {path}"),
        )
        .param("path", path)
        .into());
    }
    if !force {
        let dirty = git_ok(&dir, &["status", "--porcelain=v1", "-uall"]).unwrap_or_default();
        if !dirty.trim().is_empty() {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.worktreeDirty",
                "Worktree contains modified or untracked files; use force to remove",
            )
            .into());
        }
    }
    Ok(path.to_string())
}

/// Remove a worktree made by `worktree_add`; only paths under the worktree root are accepted
pub fn worktree_remove(root: &Path, path: &str, force: bool, delete_branch: bool) -> Result<()> {
    let dir = Path::new(path).canonicalize().map_err(|_| worktree_not_found(path))?;
    let root = root.canonicalize().map_err(|_| {
        AppError::coded(
            error_codes::NOT_FOUND,
            "git.worktreeRootNotFound",
            "Worktree root directory does not exist",
        )
    })?;
    if !dir.starts_with(&root) || dir == root {
        return Err(AppError::forbidden(
            "git.worktreeOutsideRoot",
            format!("Only worktrees inside the worktree root can be removed: {path}"),
        )
        .param("path", path)
        .into());
    }
    let common = git_ok(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let common = std::path::PathBuf::from(common.trim());
    let branch = git_ok(&dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().map(|s| s.trim().to_string());
    unlink_worktree_deps(&dir);
    // The path as given: git may not understand the verbatim (\\?\) form canonicalize returns on Windows
    let target = path.to_string();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&target);
    // Run from the shared git dir: git refuses to remove the worktree it is running in
    git_ok(&common, &args)?;
    if let (true, Some(b)) = (delete_branch, branch.filter(|b| !b.is_empty())) {
        git_ok(&common, &["branch", "-D", &b])?;
    }
    Ok(())
}

/// Remove any linked (non-main) worktree belonging to `cwd`'s repository, including sibling worktrees and prunable entries
pub fn worktree_remove_in_repo(cwd: &str, path: &str, force: bool, delete_branch: bool) -> Result<()> {
    let dir_input = crate::paths::expand(cwd);
    let root = repo_root(&dir_input).ok_or_else(not_git_repo)?;
    let listed = worktrees_with(cwd, false)?;
    let default_branch = listed["defaultBranch"].as_str().map(str::to_string);
    let req_canon_key = Path::new(path)
        .canonicalize()
        .ok()
        .map(|p| norm_path_key(&p.to_string_lossy()));
    let req_raw_key = norm_path_key(path);

    let entry = listed["worktrees"]
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|w| {
                let Some(wp) = w["path"].as_str() else { return false };
                let wp_raw = norm_path_key(wp);
                if wp_raw == req_raw_key {
                    return true;
                }
                if let Some(ref ck) = req_canon_key {
                    let wp_canon = Path::new(wp)
                        .canonicalize()
                        .ok()
                        .map(|p| norm_path_key(&p.to_string_lossy()));
                    if wp_canon.as_deref() == Some(ck.as_str()) {
                        return true;
                    }
                }
                false
            })
        })
        .ok_or_else(|| worktree_not_found(path))?
        .clone();

    if entry["isMain"].as_bool().unwrap_or(false) {
        return Err(AppError::forbidden(
            "git.cannotRemoveMainWorktree",
            "Cannot remove the main repository directory",
        )
        .into());
    }
    if entry["bare"].as_bool().unwrap_or(false) {
        return Err(AppError::forbidden(
            "git.cannotRemoveBareRepo",
            "Cannot remove a bare repository",
        )
        .into());
    }
    let wt_path = entry["path"]
        .as_str()
        .ok_or_else(|| AppError::i18n("git.invalidWorktreePath", "Invalid worktree path"))?
        .to_string();
    let branch = entry["branch"].as_str().map(str::to_string);
    let prunable = entry["prunable"].as_bool().unwrap_or(false);

    let common = git_ok(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let common = std::path::PathBuf::from(common.trim());

    if prunable || !Path::new(&wt_path).exists() {
        git_ok(&common, &["worktree", "prune"])?;
    } else {
        unlink_worktree_deps(Path::new(&wt_path));
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&wt_path);
        git_ok(&common, &args)?;
    }

    if delete_branch {
        if let Some(b) = branch.filter(|b| !b.is_empty() && default_branch.as_deref() != Some(b.as_str())) {
            if git(&common, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{b}")])
                .is_ok_and(|o| o.status.success())
            {
                let flag = if force { "-D" } else { "-d" };
                if let Err(e) = git_ok(&common, &["branch", flag, &b]) {
                    let msg = e.to_string();
                    if !force && (msg.contains("not fully merged") || msg.contains("git branch -D")) {
                        return Err(branch_not_merged(&b));
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// Safely remove clean, merged linked worktrees in the repository (skipping current, dirty, or unmerged ones)
pub fn worktree_prune(cwd: &str, paths: Option<&[String]>, delete_branches: bool) -> Result<Value> {
    worktree_prune_excluding(cwd, paths, delete_branches, &std::collections::HashSet::new())
}

/// Safely remove clean, merged linked worktrees while also skipping any paths present in `exclude_keys`
/// (each entry normalized with [`norm_path_key`] or [`canonical_path_key`], e.g. worktrees still bound to open sessions).
pub fn worktree_prune_excluding(
    cwd: &str,
    paths: Option<&[String]>,
    delete_branches: bool,
    exclude_keys: &std::collections::HashSet<String>,
) -> Result<Value> {
    worktree_prune_excluding_with_hook(cwd, paths, delete_branches, exclude_keys, |_| {})
}

/// Same as [`worktree_prune_excluding`], invoking `before_remove(wt_path)` right before removing each
/// validated clean, merged worktree (e.g. to run trusted archive hooks and tear down shared workspace terminals).
pub fn worktree_prune_excluding_with_hook<F>(
    cwd: &str,
    paths: Option<&[String]>,
    delete_branches: bool,
    exclude_keys: &std::collections::HashSet<String>,
    mut before_remove: F,
) -> Result<Value>
where
    F: FnMut(&str),
{
    let listed = worktrees_with(cwd, true)?;
    let filter_keys: Option<std::collections::HashSet<String>> = paths.map(|ps| {
        let mut keys = std::collections::HashSet::new();
        for p in ps {
            keys.insert(norm_path_key(p));
            keys.insert(canonical_path_key(p));
        }
        keys
    });

    let mut removed: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();

    if let Some(arr) = listed["worktrees"].as_array() {
        for w in arr {
            if w["isMain"].as_bool().unwrap_or(false) || w["bare"].as_bool().unwrap_or(false) {
                continue;
            }
            let Some(wt_path) = w["path"].as_str() else { continue };
            let raw_k = norm_path_key(wt_path);
            let canon_k = canonical_path_key(wt_path);
            if let Some(ref keys) = filter_keys {
                if !keys.contains(&raw_k) && !keys.contains(&canon_k) {
                    continue;
                }
            }
            let is_current = w["isCurrent"].as_bool().unwrap_or(false);
            let prunable = w["prunable"].as_bool().unwrap_or(false);
            let dirty_count = w["dirtyCount"].as_u64().unwrap_or(0);
            let merged = w["merged"].as_bool().unwrap_or(false);

            if is_current {
                skipped.push(json!({
                    "path": wt_path,
                    "reason": "Currently browsing this worktree",
                    "reasonDetail": ErrorDetail::new("git.pruneSkipCurrent"),
                }));
                continue;
            }
            if exclude_keys.contains(&raw_k) || exclude_keys.contains(&canon_k) {
                skipped.push(json!({
                    "path": wt_path,
                    "reason": "This worktree still has an active session bound to it",
                    "reasonDetail": ErrorDetail::new("git.pruneSkipActiveSession"),
                }));
                continue;
            }
            if !prunable && dirty_count > 0 {
                skipped.push(json!({
                    "path": wt_path,
                    "reason": "Worktree has uncommitted changes",
                    "reasonDetail": ErrorDetail::new("git.pruneSkipDirty"),
                }));
                continue;
            }
            if !prunable && !merged {
                skipped.push(json!({
                    "path": wt_path,
                    "reason": "Branch has not been merged into the default branch",
                    "reasonDetail": ErrorDetail::new("git.pruneSkipUnmerged"),
                }));
                continue;
            }
            before_remove(wt_path);
            match worktree_remove_in_repo(cwd, wt_path, false, delete_branches) {
                Ok(()) => removed.push(wt_path.to_string()),
                Err(e) => {
                    let mut entry = json!({ "path": wt_path, "reason": e.to_string() });
                    if let Some(detail) = e.downcast_ref::<AppError>().and_then(|ae| ae.detail.clone()) {
                        entry["reasonDetail"] = json!(detail);
                    }
                    skipped.push(entry);
                }
            }
        }
    }

    Ok(json!({ "removed": removed, "skipped": skipped }))
}

/// Best-effort synchronous removal with brief retries for Windows file-handle release
pub fn worktree_remove_best_effort(root: &Path, path: &str, force: bool, delete_branch: bool) -> bool {
    if worktree_remove(root, path, force, delete_branch).is_ok() {
        return true;
    }
    for ms in [150u64, 300, 600] {
        std::thread::sleep(std::time::Duration::from_millis(ms));
        if worktree_remove(root, path, force, delete_branch).is_ok() {
            return true;
        }
    }
    false
}

pub(crate) fn is_git_ignored(repo: &Path, rel: &str) -> bool {
    git(repo, &["check-ignore", "-q", "--", rel])
        .is_ok_and(|o| o.status.success())
}

pub(crate) fn link_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let dst_s = dst.to_string_lossy().to_string();
        let src_s = src.to_string_lossy().to_string();
        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J", &dst_s, &src_s])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if st.success() {
            Ok(())
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::Other, "mklink failed"))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (src, dst);
        Ok(())
    }
}

/// Trailing-slash rules like `node_modules/` ignore directories in the main repo but do not match
/// Unix symlinks; add `/<rel>` to shared `.git/info/exclude` when a linked dependency is unignored
pub(crate) fn ensure_worktree_link_ignored(wt_dir: &Path, rel: &str) {
    if is_git_ignored(wt_dir, rel) {
        return;
    }
    let Ok(common) = git_ok(wt_dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) else {
        return;
    };
    let exclude = Path::new(common.trim()).join("info").join("exclude");
    if let Some(parent) = exclude.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let entry = format!("/{rel}");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == entry) {
        return;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&entry);
    updated.push('\n');
    let _ = std::fs::write(&exclude, updated);
}

/// Validate that `rel` stays strictly inside `wt_dir` without traversing or overwriting symlinks.
pub(crate) fn safe_worktree_dest(wt_dir: &Path, wt_canon: &Path, rel: &str) -> Option<std::path::PathBuf> {
    let rel = rel.trim_matches('/');
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return None;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cur = wt_dir.to_path_buf();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        if seg.is_empty() || *seg == "." || *seg == ".." {
            return None;
        }
        cur.push(seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
        }
    }
    let leaf = parts.last()?;
    if leaf.is_empty() || *leaf == "." || *leaf == ".." {
        return None;
    }
    let dst = wt_dir.join(rel);
    // Reject existing files and dangling symlinks at the destination path.
    if std::fs::symlink_metadata(&dst).is_ok() {
        return None;
    }
    if let Some(parent) = dst.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let parent_canon = parent.canonicalize().ok()?;
        if !parent_canon.starts_with(wt_canon) {
            return None;
        }
    }
    Some(dst)
}

/// Prepare a newly created worktree so tests and builds work immediately:
/// copy gitignored `.env*` files (root + 1st-level subdirs, only when ignored on both branches) and symlink/junction heavy ignored dependency folders
fn prepare_worktree_env(main_repo: &Path, wt_dir: &Path) {
    const ENV_MAX_BYTES: u64 = 1024 * 1024;
    let Ok(wt_canon) = wt_dir.canonicalize() else {
        return;
    };
    let copy_env_in = |sub: Option<&str>| {
        if let Some(s) = sub {
            let wt_sub = wt_dir.join(s);
            if !std::fs::symlink_metadata(&wt_sub).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
                return;
            }
        }
        let src_dir = sub.map(|s| main_repo.join(s)).unwrap_or_else(|| main_repo.to_path_buf());
        let Ok(entries) = std::fs::read_dir(&src_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if !name_s.starts_with(".env") {
                continue;
            }
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() > ENV_MAX_BYTES {
                continue;
            }
            let rel = match sub {
                Some(s) => format!("{s}/{name_s}"),
                None => name_s.to_string(),
            };
            if !is_git_ignored(main_repo, &rel) || !is_git_ignored(wt_dir, &rel) {
                continue;
            }
            let Some(dst) = safe_worktree_dest(wt_dir, &wt_canon, &rel) else {
                continue;
            };
            let _ = std::fs::copy(entry.path(), &dst);
        }
    };
    copy_env_in(None);
    if let Ok(entries) = std::fs::read_dir(main_repo) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if matches!(name_s.as_ref(), ".git" | "node_modules" | "target" | ".venv" | "venv") {
                continue;
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                copy_env_in(Some(&name_s));
            }
        }
    }
    for rel in ["node_modules", "app/node_modules", ".venv", "venv"] {
        let src = main_repo.join(rel);
        if !src.is_dir() || !is_git_ignored(main_repo, rel) {
            continue;
        }
        if let Some((parent, _)) = rel.split_once('/') {
            let wt_parent = wt_dir.join(parent);
            if !std::fs::symlink_metadata(&wt_parent).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
                continue;
            }
        }
        let Some(dst) = safe_worktree_dest(wt_dir, &wt_canon, rel) else {
            continue;
        };
        if link_dir(&src, &dst).is_ok() {
            ensure_worktree_link_ignored(wt_dir, rel);
        }
    }
    crate::worktree_config::apply_repo_worktree_files(main_repo, wt_dir, &wt_canon);
}

/// Create a managed Git worktree for a user session (`worktree_add` + `.env` / dependency linking)
pub fn worktree_add_session(
    root: &Path,
    cwd: &str,
    folder_name: &str,
    branch: Option<&str>,
    auto_branch: Option<&str>,
    base: Option<&str>,
    temporary_branch: bool,
) -> Result<(String, yi_proto::SessionWorktree)> {
    let dir = crate::paths::expand(cwd);
    let main_repo = main_repo_root(&dir).ok_or_else(not_git_repo)?;
    let base_arg = base.map(str::trim).filter(|s| !s.is_empty());
    if let Some(b) = base_arg {
        if b.starts_with('-') {
            return Err(invalid_base_ref(b));
        }
    }
    let base_branch = match base_arg {
        Some(b) => {
            if git(&main_repo, &["show-ref", "--verify", "-q", &format!("refs/heads/{b}")])
                .is_ok_and(|o| o.status.success())
            {
                Some(b.to_string())
            } else {
                None
            }
        }
        None => git_ok(&dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                git_ok(&main_repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            }),
    };
    let resolve_ref = base_arg.unwrap_or("HEAD");
    let base_commit = git_ok(&dir, &["rev-parse", "--verify", "-q", &format!("{resolve_ref}^{{commit}}")])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_for_add = base_arg.or(base_commit.as_deref());
    let main_cwd = native_worktree_path(&main_repo.to_string_lossy());
    let (chosen_branch, is_temporary) = match branch.map(str::trim).filter(|s| !s.is_empty()) {
        Some(explicit) => (explicit.to_string(), false),
        None => {
            let desired = match auto_branch.map(str::trim).filter(|s| !s.is_empty()) {
                Some(semantic) => semantic.to_string(),
                None => format_temporary_worktree_branch(folder_name),
            };
            (resolve_available_branch_name(&main_repo, &desired)?, temporary_branch)
        }
    };
    let added = worktree_add(root, &main_cwd, folder_name, Some(&chosen_branch), base_for_add)?;
    let wt_path = added["path"]
        .as_str()
        .ok_or_else(|| {
            AppError::i18n(
                "git.worktreeCreateMissingPath",
                "Worktree creation result is missing path",
            )
        })?
        .to_string();
    let wt_branch = added["branch"]
        .as_str()
        .ok_or_else(|| {
            AppError::i18n(
                "git.worktreeCreateMissingBranch",
                "Worktree creation result is missing branch",
            )
        })?
        .to_string();
    prepare_worktree_env(&main_repo, Path::new(&wt_path));
    Ok((
        wt_path,
        yi_proto::SessionWorktree {
            repo_root: main_cwd,
            branch: wt_branch,
            base_branch,
            base_commit,
            temporary_branch: is_temporary,
            attached: false,
        },
    ))
}

/// Detect whether `cwd` is an existing linked git worktree distinct from its primary repository checkout
pub fn detect_existing_worktree(cwd: &str) -> Option<yi_proto::SessionWorktree> {
    let dir = crate::paths::expand(cwd);
    let wt_root = repo_root(&dir)?;
    let main_repo = main_repo_root(&dir)?;
    let wt_canon = wt_root.canonicalize().unwrap_or_else(|_| wt_root.clone());
    let main_canon = main_repo.canonicalize().unwrap_or_else(|_| main_repo.clone());
    if norm_path_key(&wt_canon.to_string_lossy()) == norm_path_key(&main_canon.to_string_lossy()) {
        return None;
    }
    let branch = git_ok(&wt_root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            git_ok(&wt_root, &["rev-parse", "--short", "HEAD"])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "HEAD".to_string());
    let base_branch = git_ok(&main_repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| detect_default_branch(&main_repo));
    let base_commit = base_branch
        .as_deref()
        .and_then(|b| git_ok(&wt_root, &["merge-base", b, "HEAD"]).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(yi_proto::SessionWorktree {
        repo_root: native_worktree_path(&main_repo.to_string_lossy()),
        branch,
        base_branch,
        base_commit,
        temporary_branch: false,
        attached: true,
    })
}

/// True only when a session-bound worktree has no uncommitted changes and 0 commits ahead of its base branch/commit
pub fn worktree_is_clean_and_merged(wt_cwd: &str, wt: &yi_proto::SessionWorktree) -> bool {
    let dir = crate::paths::expand(wt_cwd);
    let Some(wt_root) = repo_root(&dir) else {
        return false;
    };
    let Ok(st) = git_ok(&wt_root, &["status", "--porcelain"]) else {
        return false;
    };
    if !st.trim().is_empty() {
        return false;
    }
    let Some(base_ref) = wt.base_branch.as_deref().or(wt.base_commit.as_deref()) else {
        return false;
    };
    git_ok(&wt_root, &["rev-list", "--count", &format!("{base_ref}..HEAD")])
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .is_some_and(|ahead| ahead == 0)
}

/// Normalize a path for equality checks across platforms (strip \\?\ verbatim prefix, unify separators, fold case on Windows)
pub(crate) fn norm_path_key(p: &str) -> String {
    let s = p.strip_prefix(r"\\?\").unwrap_or(p).replace('\\', "/");
    let s = s.trim_end_matches('/');
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s.to_string()
    }
}

/// Canonicalize `p` when present on disk, then normalize with [`norm_path_key`] so symlink/case/separator variants match
pub(crate) fn canonical_path_key(p: &str) -> String {
    let expanded = crate::paths::expand(p);
    expanded
        .canonicalize()
        .ok()
        .map(|c| norm_path_key(&c.to_string_lossy()))
        .unwrap_or_else(|| norm_path_key(&expanded.to_string_lossy()))
}

/// Convert a git worktree path to a native display path (Windows uses backslashes; strip any \\?\ prefix)
fn native_worktree_path(raw: &str) -> String {
    let s = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if cfg!(windows) {
        s.replace('/', "\\")
    } else {
        s.to_string()
    }
}

/// List all worktrees belonging to the git repository containing `cwd` (including user- or AI-created worktrees anywhere on disk)
pub fn worktrees(cwd: &str) -> Result<Value> {
    worktrees_with(cwd, false)
}

/// List all worktrees of the repo, optionally enriching each with dirty count, ahead/behind, and merged status
pub fn worktrees_with(cwd: &str, details: bool) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "current": null, "defaultBranch": null, "worktrees": [] }));
    };
    let current_canon = root.canonicalize().unwrap_or_else(|_| root.clone());
    let current_key = norm_path_key(&current_canon.to_string_lossy());
    let default_branch = detect_default_branch(&root);
    let out = git_ok(&root, &["worktree", "list", "--porcelain"])?;

    #[derive(Clone)]
    struct RawWt {
        path: String,
        head: String,
        branch: Option<String>,
        detached: bool,
        is_main: bool,
        is_current: bool,
        bare: bool,
        prunable: bool,
    }

    let mut raw_items: Vec<RawWt> = Vec::new();
    let mut path: Option<String> = None;
    let mut head = String::new();
    let mut branch: Option<String> = None;
    let mut detached = false;
    let mut bare = false;
    let mut prunable = false;

    let flush = |raw_items: &mut Vec<RawWt>,
                 path: &mut Option<String>,
                 head: &mut String,
                 branch: &mut Option<String>,
                 detached: &mut bool,
                 bare: &mut bool,
                 prunable: &mut bool| {
        if let Some(raw_path) = path.take() {
            let native = native_worktree_path(&raw_path);
            let item_canon = Path::new(&native)
                .canonicalize()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| native.clone());
            let is_current = norm_path_key(&item_canon) == current_key;
            let is_main = raw_items.is_empty();
            raw_items.push(RawWt {
                path: native,
                head: head.clone(),
                branch: branch.take(),
                detached: *detached,
                is_main,
                is_current,
                bare: *bare,
                prunable: *prunable,
            });
        }
        head.clear();
        *branch = None;
        *detached = false;
        *bare = false;
        *prunable = false;
    };

    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            flush(&mut raw_items, &mut path, &mut head, &mut branch, &mut detached, &mut bare, &mut prunable);
            continue;
        }
        if let Some(v) = line.strip_prefix("worktree ") {
            flush(&mut raw_items, &mut path, &mut head, &mut branch, &mut detached, &mut bare, &mut prunable);
            path = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("HEAD ") {
            head = v.to_string();
        } else if let Some(v) = line.strip_prefix("branch ") {
            branch = Some(v.strip_prefix("refs/heads/").unwrap_or(v).to_string());
        } else if line == "detached" {
            detached = true;
        } else if line == "bare" {
            bare = true;
        } else if line.starts_with("prunable") {
            prunable = true;
        }
    }
    flush(&mut raw_items, &mut path, &mut head, &mut branch, &mut detached, &mut bare, &mut prunable);

    let mut branch_track: std::collections::HashMap<String, (Option<String>, Option<u64>, Option<u64>)> =
        std::collections::HashMap::new();
    let mut merged_set: std::collections::HashSet<String> = std::collections::HashSet::new();

    if details {
        let fmt = format!("--format=%(refname:short){FS}%(upstream:short){FS}%(upstream:track){RS}");
        if let Ok(br_out) = git_ok(&root, &["for-each-ref", &fmt, "refs/heads"]) {
            for rec in br_out.split(RS).map(|r| r.trim_start_matches('\n')).filter(|r| !r.is_empty()) {
                let f: Vec<&str> = rec.splitn(3, FS).collect();
                if let [name, upstream, track] = f[..] {
                    let (ahead, behind) = parse_track(track);
                    branch_track.insert(
                        name.to_string(),
                        (if upstream.is_empty() { None } else { Some(upstream.to_string()) }, ahead, behind),
                    );
                }
            }
        }
        if let Some(ref def) = default_branch {
            if let Ok(m_out) = git_ok(&root, &["for-each-ref", &format!("--merged={def}"), "--format=%(refname:short)", "refs/heads"]) {
                for line in m_out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                    merged_set.insert(line.to_string());
                }
            }
        }
    }

    let mut detail_checked = 0usize;
    let items: Vec<Value> = raw_items
        .iter()
        .map(|w| {
            let mut obj = json!({
                "path": w.path,
                "head": w.head,
                "branch": w.branch,
                "detached": w.detached,
                "isMain": w.is_main,
                "isCurrent": w.is_current,
                "bare": w.bare,
                "prunable": w.prunable,
            });
            if details && !w.bare && detail_checked < 60 {
                detail_checked += 1;
                let (upstream, ahead, behind) = w
                    .branch
                    .as_deref()
                    .and_then(|b| branch_track.get(b))
                    .cloned()
                    .unwrap_or((None, None, None));

                let dirty_count = if !w.prunable && Path::new(&w.path).is_dir() {
                    git_ok(Path::new(&w.path), &["status", "--porcelain"])
                        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count() as u64)
                        .unwrap_or(0)
                } else {
                    0
                };

                let is_default_branch = w.branch.as_deref().is_some_and(|b| {
                    default_branch.as_deref() == Some(b)
                        || default_branch
                            .as_deref()
                            .and_then(|d| d.strip_prefix("origin/"))
                            == Some(b)
                });
                let merged = if w.is_main || w.prunable || is_default_branch {
                    false
                } else if let Some(ref br) = w.branch {
                    merged_set.contains(br)
                } else if !w.head.is_empty() {
                    default_branch.as_deref().is_some_and(|def| {
                        git(&root, &["merge-base", "--is-ancestor", &w.head, def])
                            .is_ok_and(|o| o.status.success())
                    })
                } else {
                    false
                };

                let ahead_base = if !w.is_main && !w.prunable && !is_default_branch {
                    if merged {
                        Some(0u64)
                    } else if let Some(ref def) = default_branch {
                        let rev = w.branch.as_deref().or(if !w.head.is_empty() { Some(w.head.as_str()) } else { None });
                        rev.and_then(|r| {
                            git_ok(&root, &["rev-list", "--count", &format!("{def}..{r}")])
                                .ok()
                                .and_then(|s| s.trim().parse::<u64>().ok())
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(map) = obj.as_object_mut() {
                    map.insert("dirtyCount".into(), json!(dirty_count));
                    map.insert("upstream".into(), json!(upstream));
                    map.insert("ahead".into(), json!(ahead));
                    map.insert("behind".into(), json!(behind));
                    map.insert("aheadBase".into(), json!(ahead_base));
                    map.insert("merged".into(), json!(merged));
                }
            }
            obj
        })
        .collect();

    let main_path = items
        .first()
        .and_then(|v| v["path"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| native_worktree_path(&root.to_string_lossy()));

    Ok(json!({
        "repo": main_path,
        "current": native_worktree_path(&root.to_string_lossy()),
        "defaultBranch": default_branch,
        "worktrees": items,
    }))
}

/// Detect the repository's default branch name (origin/HEAD -> local main/master -> origin/main|master -> current branch)
fn detect_default_branch(root: &Path) -> Option<String> {
    let mut candidates: Vec<String> = Vec::with_capacity(5);
    let sym = git_ok(root, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref sym) = sym {
        let short = sym.strip_prefix("origin/").unwrap_or(sym);
        if !short.is_empty() {
            candidates.push(format!("refs/heads/{short}"));
        }
        candidates.push(format!("refs/remotes/{sym}"));
    }
    for cand in ["refs/heads/main", "refs/heads/master", "refs/remotes/origin/main", "refs/remotes/origin/master"] {
        if !candidates.iter().any(|c| c == cand) {
            candidates.push(cand.to_string());
        }
    }
    let mut args = vec!["for-each-ref", "--format=%(refname)"];
    args.extend(candidates.iter().map(String::as_str));
    if let Ok(out) = git_ok(root, &args) {
        let present: std::collections::HashSet<&str> = out.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
        for full_ref in &candidates {
            if present.contains(full_ref.as_str()) {
                return Some(
                    full_ref
                        .strip_prefix("refs/heads/")
                        .or_else(|| full_ref.strip_prefix("refs/remotes/"))
                        .unwrap_or(full_ref)
                        .to_string(),
                );
            }
        }
    }
    git_ok(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse ahead/behind counts from a `git status --porcelain=v1 -b -z` leading `## ...` record.
/// Returns `(None, None)` when there is no upstream or upstream is `[gone]`, and `(Some(ahead), Some(behind))` when tracked.
fn parse_status_branch_track(header: &str) -> (Option<u64>, Option<u64>) {
    let Some(rest) = header.strip_prefix("## ") else {
        return (None, None);
    };
    let Some((_, after_dots)) = rest.split_once("...") else {
        return (None, None);
    };
    if let Some((_, bracket)) = after_dots.split_once(" [") {
        let trimmed = bracket.trim_end_matches(']');
        if trimmed.split(',').any(|p| p.trim() == "gone") {
            return (None, None);
        }
        let (ahead, behind) = parse_track(trimmed);
        return (Some(ahead.unwrap_or(0)), Some(behind.unwrap_or(0)));
    }
    (Some(0), Some(0))
}

/// Parse `[ahead 2, behind 1]` / `[ahead 3]` / `[behind 1]` from `%(upstream:track)`
fn parse_track(track: &str) -> (Option<u64>, Option<u64>) {
    let mut ahead = None;
    let mut behind = None;
    let inner = track.trim().trim_start_matches('[').trim_end_matches(']');
    for part in inner.split(',') {
        let p = part.trim();
        if let Some(n) = p.strip_prefix("ahead ") {
            ahead = n.trim().parse().ok();
        } else if let Some(n) = p.strip_prefix("behind ") {
            behind = n.trim().parse().ok();
        }
    }
    (ahead, behind)
}

/// List local branches, remote branches, the current branch, and the detected default branch
pub fn branches(cwd: &str) -> Result<Value> {
    branches_with(cwd, true)
}

/// List local branches, optional remote branches, the current branch, and the detected default branch
pub fn branches_with(cwd: &str, include_remote: bool) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "current": null, "defaultBranch": null, "branches": [], "remoteBranches": [] }));
    };
    let current = git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let default_branch = detect_default_branch(&root);
    let mut merged_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(ref def) = default_branch {
        if let Ok(m_out) = git_ok(&root, &["for-each-ref", &format!("--merged={def}"), "--format=%(refname:short)", "refs/heads"]) {
            for line in m_out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                merged_set.insert(line.to_string());
            }
        }
    }
    let fmt = format!("--format=%(HEAD){FS}%(refname:short){FS}%(upstream:short){FS}%(upstream:track){RS}");
    let out = git_ok(&root, &["for-each-ref", "--sort=-committerdate", &fmt, "refs/heads"])?;
    let mut list = Vec::new();
    for rec in out.split(RS).map(|r| r.trim_start_matches('\n')).filter(|r| !r.is_empty()) {
        let f: Vec<&str> = rec.splitn(4, FS).collect();
        let [head_mark, name, upstream, track] = f[..] else {
            continue;
        };
        let (ahead, behind) = parse_track(track);
        let merged = default_branch.as_deref() != Some(name) && merged_set.contains(name);
        list.push(json!({
            "name": name,
            "current": head_mark == "*",
            "upstream": if upstream.is_empty() { Value::Null } else { json!(upstream) },
            "ahead": ahead,
            "behind": behind,
            "merged": merged,
        }));
    }
    let remote_branches: Vec<String> = if include_remote {
        git_ok(
            &root,
            &["for-each-ref", "--sort=-committerdate", "--format=%(refname:short)", "refs/remotes"],
        )
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.contains('/') && !s.ends_with("/HEAD"))
        .map(str::to_string)
        .collect()
    } else {
        Vec::new()
    };
    Ok(json!({
        "repo": root.display().to_string(),
        "current": current,
        "defaultBranch": default_branch,
        "branches": list,
        "remoteBranches": remote_branches,
    }))
}

/// Switch to an existing branch (or remote tracking branch) or create and switch to a new branch
pub fn checkout(cwd: &str, branch: &str, create: bool, base: Option<&str>) -> Result<Value> {
    let branch = branch.trim();
    if branch.is_empty() || branch.starts_with('-') {
        return Err(invalid_branch_name(branch));
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    if git_ok(&root, &["check-ref-format", "--branch", branch]).is_err() {
        return Err(invalid_branch_name(branch));
    }
    if create {
        let mut args = vec!["checkout", "-b", branch];
        if let Some(b) = base.map(str::trim).filter(|s| !s.is_empty()) {
            if b.starts_with('-') {
                return Err(invalid_base_ref(b));
            }
            args.push(b);
        }
        if let Err(e) = git_ok(&root, &args) {
            if e.to_string().to_ascii_lowercase().contains("already exists") {
                return Err(branch_already_exists(branch));
            }
            return Err(e);
        }
        Ok(json!({ "branch": branch }))
    } else if git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .is_ok_and(|o| o.status.success())
    {
        git_ok(&root, &["checkout", branch])?;
        Ok(json!({ "branch": branch }))
    } else if git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/remotes/{branch}")])
        .is_ok_and(|o| o.status.success())
    {
        let local = branch
            .split_once('/')
            .map(|(_, rest)| rest)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid_remote_branch(branch))?;
        if git_ok(&root, &["check-ref-format", "--branch", local]).is_err() {
            return Err(invalid_branch_name(local));
        }
        if git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{local}")])
            .is_ok_and(|o| o.status.success())
        {
            git_ok(&root, &["checkout", local])?;
        } else {
            git_ok(&root, &["checkout", "--track", "-b", local, branch])?;
        }
        Ok(json!({ "branch": local }))
    } else {
        git_ok(&root, &["checkout", branch])?;
        Ok(json!({ "branch": branch }))
    }
}

/// Push the current branch to its upstream or to `remote` (setting upstream when absent)
pub fn push(cwd: &str, remote: Option<&str>, branch: Option<&str>, set_upstream: bool) -> Result<Value> {
    push_with(cwd, remote, branch, set_upstream, false)
}

/// Look up `(remote_name, remote_ref, short_upstream)` configured for a local branch.
fn branch_upstream_info(root: &Path, branch: &str) -> Option<(String, String, String)> {
    let fmt = format!("--format=%(upstream:remotename){FS}%(upstream:remoteref){FS}%(upstream:short)");
    let full_ref = format!("refs/heads/{branch}");
    let out = git_ok(root, &["for-each-ref", &fmt, &full_ref]).ok()?;
    let line = out.lines().next()?.trim_end_matches('\r');
    let parts: Vec<&str> = line.splitn(3, FS).collect();
    if parts.len() < 2 {
        return None;
    }
    let remote = parts[0].trim();
    let remote_ref = parts[1].trim();
    let short = parts.get(2).map(|s| s.trim()).unwrap_or("");
    // Ignore local-branch tracking (`branch.<name>.remote = "."`) so push/preview only treat real remotes as upstream.
    if remote.is_empty() || remote == "." || remote_ref.is_empty() {
        return None;
    }
    let short_name = if !short.is_empty() {
        short.to_string()
    } else {
        let suffix = remote_ref.strip_prefix("refs/heads/").unwrap_or(remote_ref);
        format!("{remote}/{suffix}")
    };
    Some((remote.to_string(), remote_ref.to_string(), short_name))
}

fn default_push_remote(root: &Path) -> Result<String> {
    let remotes = git_ok(root, &["remote"])?;
    let list: Vec<&str> = remotes.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
    if list.is_empty() {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.noRemoteConfigured",
            "No Git remote is configured",
        )
        .into());
    }
    if list.contains(&"origin") {
        Ok("origin".to_string())
    } else {
        Ok(list[0].to_string())
    }
}

fn ensure_configured_remote(root: &Path, r: &str) -> Result<()> {
    if r.starts_with('-') || !is_safe_ref_token(r) {
        return Err(invalid_remote_name(r));
    }
    let remotes = git_ok(root, &["remote"])?;
    let configured = remotes.lines().map(str::trim).any(|name| name == r);
    if !configured {
        return Err(invalid_remote_name(r));
    }
    Ok(())
}

/// Push the current or specified local branch, optionally using `--force-with-lease`.
pub fn push_with(
    cwd: &str,
    remote: Option<&str>,
    branch: Option<&str>,
    set_upstream: bool,
    force_with_lease: bool,
) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let explicit_branch = branch.map(str::trim).filter(|s| !s.is_empty());
    let current_branch = match explicit_branch {
        Some(b) => {
            if b.starts_with('-') || git_ok(&root, &["check-ref-format", "--branch", b]).is_err() {
                return Err(invalid_branch_name(b));
            }
            b.to_string()
        }
        None => git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::CONFLICT,
                    "git.detachedHeadPush",
                    "HEAD is detached; switch to a branch before pushing",
                )
            })?,
    };
    let explicit_remote = remote.map(str::trim).filter(|s| !s.is_empty());
    if let Some(r) = explicit_remote {
        ensure_configured_remote(&root, r)?;
    }
    let upstream_info = branch_upstream_info(&root, &current_branch);

    let (chosen_remote, mut args): (String, Vec<String>) = if explicit_remote.is_none() && explicit_branch.is_none() {
        if let Some((up_remote, _, _)) = upstream_info {
            (up_remote, vec!["push".into()])
        } else {
            let rem = default_push_remote(&root)?;
            let mut a = vec!["push".to_string()];
            if set_upstream {
                a.push("-u".into());
            }
            a.push(rem.clone());
            a.push(current_branch.clone());
            (rem, a)
        }
    } else if explicit_remote.is_none() {
        // Explicit target branch: push to that branch's configured upstream remote & refspec when present.
        if let Some((up_remote, up_ref, _)) = upstream_info {
            let refspec = format!("refs/heads/{current_branch}:{up_ref}");
            (up_remote.clone(), vec!["push".into(), up_remote, refspec])
        } else {
            let rem = default_push_remote(&root)?;
            let mut a = vec!["push".to_string()];
            if set_upstream {
                a.push("-u".into());
            }
            a.push(rem.clone());
            a.push(format!("refs/heads/{current_branch}:refs/heads/{current_branch}"));
            (rem, a)
        }
    } else {
        let rem = explicit_remote.unwrap().to_string();
        let mut a = vec!["push".to_string()];
        if set_upstream {
            a.push("-u".into());
        }
        a.push(rem.clone());
        if explicit_branch.is_some() {
            a.push(format!("refs/heads/{current_branch}:refs/heads/{current_branch}"));
        } else {
            a.push(current_branch.clone());
        }
        (rem, a)
    };
    if force_with_lease {
        args.insert(1, "--force-with-lease".into());
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git(&root, &arg_refs)?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        bail!("{msg}");
    }
    let combined = [stdout, stderr].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
    Ok(json!({
        "branch": current_branch,
        "remote": chosen_remote,
        "output": combined,
        "forceWithLease": force_with_lease,
    }))
}

fn combine_git_output(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    [stdout, stderr].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
}

/// Fetch updates from remote(s)
pub fn fetch(cwd: &str, remote: Option<&str>, prune: bool) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let explicit_remote = remote.map(str::trim).filter(|s| !s.is_empty());
    if let Some(r) = explicit_remote {
        ensure_configured_remote(&root, r)?;
    }
    let mut args = vec!["fetch"];
    if prune {
        args.push("--prune");
    }
    if let Some(r) = explicit_remote {
        args.push(r);
    } else {
        args.push("--all");
    }
    let out = git(&root, &args)?;
    let combined = combine_git_output(&out);
    if !out.status.success() {
        if combined.is_empty() {
            return Err(AppError::i18n("git.fetchFailed", "Failed to fetch remote updates").into());
        }
        bail!("{combined}");
    }
    Ok(json!({ "output": combined }))
}

/// Pull remote updates into the current branch
pub fn pull(cwd: &str, rebase: bool) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let current_branch = git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::coded(
                error_codes::CONFLICT,
                "git.detachedHeadPull",
                "HEAD is detached; switch to a branch before pulling",
            )
        })?;
    let mut args = vec!["pull"];
    if rebase {
        args.push("--rebase");
    }
    let out = git(&root, &args)?;
    let combined = combine_git_output(&out);
    if !out.status.success() {
        if rebase {
            let _ = git(&root, &["rebase", "--abort"]);
        }
        if combined.is_empty() {
            return Err(AppError::i18n("git.pullFailed", "Failed to pull remote updates").into());
        }
        bail!("{combined}");
    }
    Ok(json!({ "branch": current_branch, "output": combined }))
}

/// Merge `source` into `target` (or current HEAD branch when `target` is omitted).
/// Automatically resolves the worktree directory holding `target` if it is checked out elsewhere, and aborts cleanly on conflicts.
pub fn merge(cwd: &str, source: &str, target: Option<&str>, squash: bool, message: Option<&str>) -> Result<Value> {
    merge_with(cwd, source, target, squash, message, false)
}

/// Merge `source` into `target`, optionally preserving conflict markers in the working tree when `keep_conflicts` is true.
fn commit_gpgsign_enabled(root: &Path) -> bool {
    git_ok(root, &["config", "--bool", "--get", "commit.gpgsign"])
        .ok()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"))
}

fn worktree_dirty_count(dir: &Path) -> u64 {
    if !dir.is_dir() {
        return 0;
    }
    git_ok(dir, &["status", "--porcelain"])
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count() as u64)
        .unwrap_or(0)
}

fn find_worktree_for_branch(listed: &Value, branch: &str) -> Option<std::path::PathBuf> {
    listed["worktrees"]
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|w| {
                !w["bare"].as_bool().unwrap_or(false)
                    && !w["prunable"].as_bool().unwrap_or(false)
                    && w["branch"].as_str() == Some(branch)
            })
        })
        .and_then(|w| w["path"].as_str())
        .map(std::path::PathBuf::from)
}

enum MergeTreeOutcome {
    Clean { tree_oid: String },
    Conflicts { files: Vec<String> },
    Unsupported,
}

fn run_merge_tree(root: &Path, base_oid: &str, other_oid: &str) -> Result<MergeTreeOutcome> {
    let out = git(
        root,
        &["merge-tree", "--write-tree", "--name-only", "-z", base_oid, other_oid],
    )?;
    if out.status.success() {
        let first = out.stdout.split(|&b| b == 0).next().unwrap_or(&[]);
        let tree_oid = String::from_utf8_lossy(first).trim().to_string();
        if tree_oid.is_empty() {
            return Ok(MergeTreeOutcome::Unsupported);
        }
        return Ok(MergeTreeOutcome::Clean { tree_oid });
    }
    if out.status.code() == Some(1) {
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for part in out.stdout.split(|&b| b == 0).skip(1) {
            if part.is_empty() {
                break;
            }
            let path = String::from_utf8_lossy(part).to_string();
            if seen.insert(path.clone()) {
                files.push(path);
            }
        }
        return Ok(MergeTreeOutcome::Conflicts { files });
    }
    Ok(MergeTreeOutcome::Unsupported)
}

fn merge_conflict_aborted_err(files: &[String]) -> anyhow::Error {
    let mut err = AppError::coded(
        error_codes::CONFLICT,
        "git.mergeConflictAborted",
        "Merge conflicts detected; merge was aborted automatically. Resolve conflicts in the terminal",
    );
    if !files.is_empty() {
        err = err
            .param("count", files.len().to_string())
            .param("files", files.join(", "));
    }
    err.into()
}

/// Dry-run preview of merging/squashing `source` into `target` (or rebasing `target` onto `source`)
/// without mutating any working directory or branch ref.
pub fn merge_preview(cwd: &str, source: &str, target: Option<&str>, mode: &str) -> Result<Value> {
    let source = source.trim();
    if source.is_empty() || !is_safe_ref_token(source) {
        return Err(invalid_branch_name(source));
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let source_oid = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{source}^{{commit}}")])
        .map_err(|_| ref_not_found(source))?
        .trim()
        .to_string();

    let target_branch = match target.map(str::trim).filter(|s| !s.is_empty()) {
        None => git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::CONFLICT,
                    "git.detachedHeadMerge",
                    "HEAD is detached; switch to a branch before merging",
                )
            })?,
        Some(t) => {
            if !is_safe_ref_token(t) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "git.invalidTargetBranch",
                    format!("Invalid target branch: {t}"),
                )
                .param("branch", t)
                .into());
            }
            if !git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{t}")])
                .is_ok_and(|o| o.status.success())
            {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "git.targetBranchNotFound",
                    format!("Target branch not found: {t}"),
                )
                .param("branch", t)
                .into());
            }
            t.to_string()
        }
    };
    let target_oid = git_ok(
        &root,
        &["rev-parse", "--verify", "-q", &format!("refs/heads/{target_branch}^{{commit}}")],
    )
    .map_err(|_| ref_not_found(&target_branch))?
    .trim()
    .to_string();

    let listed = worktrees_with(cwd, false)?;
    let source_is_local = git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{source}")])
        .is_ok_and(|o| o.status.success());
    let source_wt = if source_is_local {
        find_worktree_for_branch(&listed, source)
    } else {
        None
    };
    let target_wt = find_worktree_for_branch(&listed, &target_branch);
    let source_dirty_count = source_wt.as_deref().map(worktree_dirty_count).unwrap_or(0);
    let target_dirty_count = target_wt.as_deref().map(worktree_dirty_count).unwrap_or(0);

    let target_up = branch_upstream_info(&root, &target_branch);
    let target_has_upstream = target_up.is_some();
    let target_upstream = target_up.map(|(_, _, short)| short);
    let has_remote = git_ok(&root, &["remote"])
        .ok()
        .is_some_and(|s| s.lines().any(|l| !l.trim().is_empty()));

    if source == target_branch {
        return Ok(json!({
            "source": source,
            "target": target_branch,
            "sameBranch": true,
            "alreadyUpToDate": true,
            "commitsAhead": 0,
            "commitsBehind": 0,
            "canFastForward": false,
            "commitSubjects": [],
            "sourceDirtyCount": source_dirty_count,
            "sourceWorktreePath": source_wt.map(|p| native_worktree_path(&p.to_string_lossy())),
            "targetDirtyCount": target_dirty_count,
            "targetWorktreePath": target_wt.map(|p| native_worktree_path(&p.to_string_lossy())),
            "fallbackMainDirty": false,
            "targetHasUpstream": target_has_upstream,
            "targetUpstream": target_upstream,
            "hasRemote": has_remote,
            "conflictCheckSupported": true,
            "hasConflicts": false,
            "conflictFiles": [],
        }));
    }

    let commits_ahead: u64 = git_ok(&root, &["rev-list", "--count", &format!("{target_oid}..{source_oid}")])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let commits_behind: u64 = git_ok(&root, &["rev-list", "--count", &format!("{source_oid}..{target_oid}")])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let source_is_ancestor = git(&root, &["merge-base", "--is-ancestor", &source_oid, &target_oid])
        .is_ok_and(|o| o.status.success());
    let target_is_ancestor = git(&root, &["merge-base", "--is-ancestor", &target_oid, &source_oid])
        .is_ok_and(|o| o.status.success());
    let already_up_to_date = source_is_ancestor;
    let can_fast_forward = !already_up_to_date && target_is_ancestor;

    let commit_subjects: Vec<String> = if already_up_to_date {
        Vec::new()
    } else {
        git_ok(
            &root,
            &[
                "log",
                "--reverse",
                "--max-count=20",
                "--format=%s",
                &format!("{target_oid}..{source_oid}"),
            ],
        )
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
    };

    let merge_tree_supported = supports_merge_tree_write_tree(&root);
    let can_worktreeless = target_wt.is_none()
        && ((can_fast_forward && mode != "squash")
            || (merge_tree_supported && !commit_gpgsign_enabled(&root)));
    let fallback_main_dirty = if target_wt.is_none() && !can_worktreeless && mode != "rebase" {
        let main_dir = main_repo_root(&dir).unwrap_or_else(|| root.clone());
        worktree_dirty_count(&main_dir) > 0
    } else {
        false
    };

    let mut already_up_to_date = already_up_to_date;
    let (conflict_check_supported, has_conflicts, conflict_files) =
        if already_up_to_date || can_fast_forward {
            (true, false, Vec::new())
        } else if merge_tree_supported {
            match run_merge_tree(&root, &target_oid, &source_oid)? {
                MergeTreeOutcome::Clean { tree_oid } => {
                    // Detect squash-merged or cherry-picked branches whose 3-way merge yields the exact target tree.
                    if mode != "rebase" {
                        if let Ok(target_tree) = git_ok(&root, &["rev-parse", &format!("{target_oid}^{{tree}}")]) {
                            if tree_oid == target_tree.trim() {
                                already_up_to_date = true;
                            }
                        }
                    }
                    (true, false, Vec::new())
                }
                MergeTreeOutcome::Conflicts { files } => (true, true, files),
                MergeTreeOutcome::Unsupported => (false, false, Vec::new()),
            }
        } else {
            (false, false, Vec::new())
        };
    let commits_ahead = if already_up_to_date { 0 } else { commits_ahead };
    let commit_subjects = if already_up_to_date { Vec::new() } else { commit_subjects };

    Ok(json!({
        "source": source,
        "target": target_branch,
        "sameBranch": false,
        "alreadyUpToDate": already_up_to_date,
        "commitsAhead": commits_ahead,
        "commitsBehind": commits_behind,
        "canFastForward": can_fast_forward,
        "commitSubjects": commit_subjects,
        "sourceDirtyCount": source_dirty_count,
        "sourceWorktreePath": source_wt.map(|p| native_worktree_path(&p.to_string_lossy())),
        "targetDirtyCount": target_dirty_count,
        "targetWorktreePath": target_wt.map(|p| native_worktree_path(&p.to_string_lossy())),
        "fallbackMainDirty": fallback_main_dirty,
        "targetHasUpstream": target_has_upstream,
        "targetUpstream": target_upstream,
        "hasRemote": has_remote,
        "conflictCheckSupported": conflict_check_supported,
        "hasConflicts": has_conflicts,
        "conflictFiles": conflict_files,
    }))
}

fn abort_checked_out_merge(target_dir: &Path) {
    if !git(target_dir, &["merge", "--abort"]).is_ok_and(|o| o.status.success()) {
        let _ = git(target_dir, &["reset", "--merge"]);
    }
}

fn run_checked_out_merge(
    target_dir: &Path,
    source: &str,
    target_branch: &str,
    squash: bool,
    message: Option<&str>,
    keep_conflicts: bool,
) -> Result<Value> {
    let st = git_ok(target_dir, &["status", "--porcelain"])?;
    if !st.trim().is_empty() {
        return Err(AppError::coded(
            error_codes::CONFLICT,
            "git.targetWorktreeDirty",
            "Target branch directory has uncommitted changes; commit or clean them before merging",
        )
        .into());
    }

    if squash {
        let out = git(target_dir, &["merge", "--squash", source])?;
        let combined = combine_git_output(&out);
        if !out.status.success() {
            let files = conflicted_paths(target_dir);
            if files.is_empty() {
                abort_checked_out_merge(target_dir);
                if combined.is_empty() {
                    return Err(AppError::i18n("git.mergeCommitFailed", "Failed to commit merge result").into());
                }
                bail!("{combined}");
            }
            if keep_conflicts {
                return Ok(json!({
                    "source": source,
                    "target": target_branch,
                    "conflicts": true,
                    "operation": "merge",
                    "files": files,
                    "output": combined,
                }));
            }
            abort_checked_out_merge(target_dir);
            return Err(merge_conflict_aborted_err(&files));
        }
        let staged = git(target_dir, &["diff", "--cached", "--quiet"])?;
        if staged.status.success() {
            return Ok(json!({
                "source": source,
                "target": target_branch,
                "output": "Already up to date.",
                "alreadyUpToDate": true,
            }));
        }
        let msg = message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("squash: merge {source} into {target_branch}"));
        let commit_out = git(target_dir, &["commit", "-m", &msg])?;
        let combined = combine_git_output(&commit_out);
        if !commit_out.status.success() {
            abort_checked_out_merge(target_dir);
            if combined.is_empty() {
                return Err(AppError::i18n("git.mergeCommitFailed", "Failed to commit merge result").into());
            }
            bail!("{combined}");
        }
        Ok(json!({
            "source": source,
            "target": target_branch,
            "output": combined,
            "alreadyUpToDate": false,
        }))
    } else {
        let out = git(target_dir, &["merge", "--no-edit", source])?;
        let combined = combine_git_output(&out);
        if !out.status.success() {
            let files = conflicted_paths(target_dir);
            if files.is_empty() {
                abort_checked_out_merge(target_dir);
                if combined.is_empty() {
                    return Err(AppError::i18n("git.mergeCommitFailed", "Failed to commit merge result").into());
                }
                bail!("{combined}");
            }
            if keep_conflicts {
                return Ok(json!({
                    "source": source,
                    "target": target_branch,
                    "conflicts": true,
                    "operation": "merge",
                    "files": files,
                    "output": combined,
                }));
            }
            abort_checked_out_merge(target_dir);
            return Err(merge_conflict_aborted_err(&files));
        }
        let lower = combined.to_ascii_lowercase();
        let already_up_to_date =
            lower.contains("already up to date") || lower.contains("already up-to-date");
        Ok(json!({
            "source": source,
            "target": target_branch,
            "output": combined,
            "alreadyUpToDate": already_up_to_date,
        }))
    }
}

/// Merge `source` into `target` (or current branch if `target` is None), optionally squashing,
/// keeping conflicts when `keep_conflicts` is true.
/// When `target` is an unchecked-out local branch, prefers a worktree-less fast-forward or
/// `git merge-tree --write-tree` + CAS `git update-ref` update so the main repo checkout is never disturbed.
pub fn merge_with(
    cwd: &str,
    source: &str,
    target: Option<&str>,
    squash: bool,
    message: Option<&str>,
    keep_conflicts: bool,
) -> Result<Value> {
    let source = source.trim();
    if source.is_empty() || !is_safe_ref_token(source) {
        return Err(invalid_branch_name(source));
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let source_oid = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{source}^{{commit}}")])
        .map_err(|_| ref_not_found(source))?
        .trim()
        .to_string();

    let (target_dir_opt, target_branch) = match target.map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            let cur = git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::CONFLICT,
                        "git.detachedHeadMerge",
                        "HEAD is detached; switch to a branch before merging",
                    )
                })?;
            (Some(root.clone()), cur)
        }
        Some(t) => {
            if !is_safe_ref_token(t) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "git.invalidTargetBranch",
                    format!("Invalid target branch: {t}"),
                )
                .param("branch", t)
                .into());
            }
            if !git(&root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{t}")])
                .is_ok_and(|o| o.status.success())
            {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "git.targetBranchNotFound",
                    format!("Target branch not found: {t}"),
                )
                .param("branch", t)
                .into());
            }
            let listed = worktrees_with(cwd, false)?;
            (find_worktree_for_branch(&listed, t), t.to_string())
        }
    };

    if source == target_branch {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.sameSourceAndTarget",
            "Source and target branches are the same",
        )
        .into());
    }

    if let Some(target_dir) = target_dir_opt {
        return run_checked_out_merge(&target_dir, source, &target_branch, squash, message, keep_conflicts);
    }

    // Target branch is not checked out in any worktree: prefer worktree-less object-store merge with CAS ref update.
    let target_full_ref = format!("refs/heads/{target_branch}");
    let target_oid = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{target_full_ref}^{{commit}}")])
        .map_err(|_| ref_not_found(&target_branch))?
        .trim()
        .to_string();

    if git(&root, &["merge-base", "--is-ancestor", &source_oid, &target_oid])
        .is_ok_and(|o| o.status.success())
    {
        return Ok(json!({
            "source": source,
            "target": target_branch,
            "output": "Already up to date.",
            "alreadyUpToDate": true,
        }));
    }

    let target_is_ancestor = git(&root, &["merge-base", "--is-ancestor", &target_oid, &source_oid])
        .is_ok_and(|o| o.status.success());

    let ensure_still_unchecked_out = || -> Result<()> {
        let fresh = worktrees_with(cwd, false)?;
        if find_worktree_for_branch(&fresh, &target_branch).is_some() {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.targetBranchCheckedOut",
                format!("Target branch '{target_branch}' was checked out concurrently; please retry"),
            )
            .param("branch", target_branch.as_str())
            .into());
        }
        Ok(())
    };

    let cas_update_ref = |new_oid: &str, reflog: &str| -> Result<()> {
        ensure_still_unchecked_out()?;
        let upd = git(&root, &["update-ref", "-m", reflog, &target_full_ref, new_oid, &target_oid])?;
        if !upd.status.success() {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.targetBranchMoved",
                format!("Target branch '{target_branch}' changed concurrently; please retry"),
            )
            .param("branch", target_branch.as_str())
            .into());
        }
        Ok(())
    };

    if !squash && target_is_ancestor {
        let reflog = format!("merge {source}: Fast-forward");
        cas_update_ref(&source_oid, &reflog)?;
        return Ok(json!({
            "source": source,
            "target": target_branch,
            "output": format!("Fast-forward {target_branch} to {source}"),
            "alreadyUpToDate": false,
            "fastForward": true,
            "worktreeless": true,
        }));
    }

    if supports_merge_tree_write_tree(&root) && !commit_gpgsign_enabled(&root) {
        match run_merge_tree(&root, &target_oid, &source_oid)? {
            MergeTreeOutcome::Conflicts { files } => {
                return Err(merge_conflict_aborted_err(&files));
            }
            MergeTreeOutcome::Clean { tree_oid } => {
                let (new_oid, reflog) = if squash {
                    let target_tree = git_ok(&root, &["rev-parse", &format!("{target_oid}^{{tree}}")])?
                        .trim()
                        .to_string();
                    if tree_oid == target_tree {
                        return Ok(json!({
                            "source": source,
                            "target": target_branch,
                            "output": "Already up to date.",
                            "alreadyUpToDate": true,
                        }));
                    }
                    let mut msg = message
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("squash: merge {source} into {target_branch}"));
                    if !msg.ends_with('\n') {
                        msg.push('\n');
                    }
                    let oid = git_stdin_ok(
                        &root,
                        &["commit-tree", &tree_oid, "-p", &target_oid, "-F", "-"],
                        &[],
                        msg.as_bytes(),
                    )?
                    .trim()
                    .to_string();
                    (oid, format!("squash: merge {source} into {target_branch}"))
                } else {
                    let msg = format!("Merge branch '{source}' into {target_branch}\n");
                    let oid = git_stdin_ok(
                        &root,
                        &["commit-tree", &tree_oid, "-p", &target_oid, "-p", &source_oid, "-F", "-"],
                        &[],
                        msg.as_bytes(),
                    )?
                    .trim()
                    .to_string();
                    (oid, format!("merge {source}: Merge made by the 'ort' strategy."))
                };
                cas_update_ref(&new_oid, &reflog)?;
                return Ok(json!({
                    "source": source,
                    "target": target_branch,
                    "output": format!("Updated {target_branch} to {new_oid}"),
                    "alreadyUpToDate": false,
                    "worktreeless": true,
                }));
            }
            MergeTreeOutcome::Unsupported => {
                // Fall through to legacy checkout-and-restore path below.
            }
        }
    }

    // Legacy fallback (Git < 2.38, commit.gpgsign enabled, or merge-tree unsupported):
    // temporarily check out target in main repo (when clean) and restore main repo's original HEAD afterward.
    let main_dir = main_repo_root(&dir).unwrap_or_else(|| root.clone());
    let st = git_ok(&main_dir, &["status", "--porcelain"])?;
    if !st.trim().is_empty() {
        return Err(AppError::coded(
            error_codes::CONFLICT,
            "git.mainRepoDirtyForTarget",
            "Target branch is not checked out and the main repository has uncommitted changes; commit or clean them first",
        )
        .into());
    }
    let prev_branch = git_ok(&main_dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let prev_oid = if prev_branch.is_none() {
        git_ok(&main_dir, &["rev-parse", "--verify", "-q", "HEAD"])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    git_ok(&main_dir, &["checkout", &target_branch])?;
    let res = run_checked_out_merge(&main_dir, source, &target_branch, squash, message, keep_conflicts);
    let kept_conflicts = res
        .as_ref()
        .ok()
        .and_then(|v| v["conflicts"].as_bool())
        .unwrap_or(false);
    if !kept_conflicts {
        if let Some(ref b) = prev_branch {
            let _ = git(&main_dir, &["checkout", b]);
        } else if let Some(ref oid) = prev_oid {
            let _ = git(&main_dir, &["checkout", "--detach", oid]);
        }
    }
    res
}

/// Rebase the current branch onto `onto`, aborting cleanly if conflicts occur
pub fn rebase(cwd: &str, onto: &str) -> Result<Value> {
    rebase_with(cwd, onto, false)
}

/// Rebase the current branch onto `onto`, optionally keeping conflict markers when `keep_conflicts` is true.
pub fn rebase_with(cwd: &str, onto: &str, keep_conflicts: bool) -> Result<Value> {
    let onto = onto.trim();
    if onto.is_empty() || !is_safe_ref_token(onto) {
        return Err(invalid_base_ref(onto));
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let current_branch = git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::coded(
                error_codes::CONFLICT,
                "git.detachedHeadRebase",
                "HEAD is detached; cannot rebase",
            )
        })?;
    if !git(&root, &["rev-parse", "--verify", "-q", &format!("{onto}^{{commit}}")])
        .is_ok_and(|o| o.status.success())
    {
        return Err(ref_not_found(onto));
    }
    let st = git_ok(&root, &["status", "--porcelain"])?;
    if !st.trim().is_empty() {
        return Err(AppError::coded(
            error_codes::CONFLICT,
            "git.dirtyWorktreeForRebase",
            "Working tree has uncommitted changes; commit or discard them before rebasing",
        )
        .into());
    }
    let out = git(&root, &["rebase", onto])?;
    let combined = combine_git_output(&out);
    if !out.status.success() {
        if keep_conflicts {
            let files = conflicted_paths(&root);
            return Ok(json!({
                "branch": current_branch,
                "onto": onto,
                "conflicts": true,
                "operation": "rebase",
                "files": files,
                "output": combined,
            }));
        }
        let _ = git(&root, &["rebase", "--abort"]);
        return Err(AppError::coded(
            error_codes::CONFLICT,
            "git.rebaseConflictAborted",
            "Rebase conflicts detected; rebase was aborted automatically. Resolve conflicts in the terminal",
        )
        .into());
    }
    Ok(json!({
        "branch": current_branch,
        "onto": onto,
        "output": combined,
    }))
}

fn conflicted_paths(root: &Path) -> Vec<String> {
    let Ok(out) = git_ok(root, &["diff", "--name-only", "--diff-filter=U"]) else {
        return Vec::new();
    };
    out.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

fn active_conflict_op(root: &Path) -> Option<&'static str> {
    let git_dir_s = git_ok(root, &["rev-parse", "--path-format=absolute", "--git-dir"]).ok()?;
    let gd = Path::new(git_dir_s.trim());
    if gd.join("rebase-merge").exists() || gd.join("rebase-apply").exists() || gd.join("REBASE_HEAD").exists() {
        return Some("rebase");
    }
    if gd.join("MERGE_HEAD").exists() {
        return Some("merge");
    }
    if gd.join("CHERRY_PICK_HEAD").exists() {
        return Some("cherry-pick");
    }
    if gd.join("SQUASH_MSG").exists() {
        return Some("squash");
    }
    None
}

/// Inspect active merge/rebase/cherry-pick conflict state and unmerged paths.
pub fn conflict_status(cwd: &str) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "inConflict": false, "operation": null, "files": [] }));
    };
    let op = active_conflict_op(&root);
    let files = conflicted_paths(&root);
    let in_conflict = op.is_some() || !files.is_empty();
    Ok(json!({
        "inConflict": in_conflict,
        "operation": op,
        "files": files,
    }))
}

/// Abort an in-progress merge, rebase, cherry-pick, or squash conflict.
pub fn conflict_abort(cwd: &str) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let op = active_conflict_op(&root);
    let out = match op {
        Some("rebase") => git(&root, &["rebase", "--abort"])?,
        Some("merge") => git(&root, &["merge", "--abort"])?,
        Some("cherry-pick") => git(&root, &["cherry-pick", "--abort"])?,
        Some("squash") | None => git(&root, &["reset", "--merge"])?,
        _ => git(&root, &["reset", "--merge"])?,
    };
    let combined = combine_git_output(&out);
    if !out.status.success() {
        bail!("{}", if combined.is_empty() { "Failed to abort git conflict".to_string() } else { combined });
    }
    Ok(json!({ "aborted": op.unwrap_or("merge"), "output": combined }))
}

/// Synthesize a concise Conventional Commit message from the selected (or all changed) files.
pub fn generate_commit_msg(cwd: &str, paths: Option<&[String]>) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    if let Some(ps) = paths {
        check_paths(ps)?;
    }
    let ch = changes_with(cwd, false, paths)?;
    let files = ch["files"].as_array().cloned().unwrap_or_default();
    if files.is_empty() {
        return Ok(json!({ "message": "", "files": 0 }));
    }
    let mut added = 0usize;
    let mut deleted = 0usize;
    let mut modified = 0usize;
    let mut docs_only = true;
    let mut tests_only = true;
    let mut styles_only = true;
    let mut scopes: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut file_names: Vec<String> = Vec::new();
    for f in &files {
        let p = f["path"].as_str().unwrap_or("");
        let st = f["status"].as_str().unwrap_or("M");
        match st {
            "A" | "?" | "new" => added += 1,
            "D" | "deleted" => deleted += 1,
            _ => modified += 1,
        }
        let lower = p.to_ascii_lowercase();
        if !(lower.ends_with(".md") || lower.starts_with("docs/")) {
            docs_only = false;
        }
        if !(lower.contains("test") || lower.contains("spec") || lower.starts_with("tests/")) {
            tests_only = false;
        }
        if !(lower.ends_with(".css") || lower.ends_with(".scss")) {
            styles_only = false;
        }
        let parts: Vec<&str> = p.split('/').collect();
        if parts.len() >= 2 {
            let scope = if (parts[0] == "crates" || parts[0] == "packages" || parts[0] == "apps") && parts.len() >= 3 {
                parts[1]
            } else if parts[0] == "app" && parts.len() >= 3 && parts[1] == "src" {
                parts.get(2).copied().unwrap_or("app")
            } else {
                parts[0]
            };
            *scopes.entry(scope.to_string()).or_insert(0) += 1;
        }
        if let Some(name) = Path::new(p).file_stem().and_then(|s| s.to_str()) {
            file_names.push(name.to_string());
        }
    }
    let branch_hint = current_branch(&root).unwrap_or_default().to_ascii_lowercase();
    let kind = if docs_only {
        "docs"
    } else if tests_only {
        "test"
    } else if styles_only {
        "style"
    } else if branch_hint.starts_with("fix/") || branch_hint.starts_with("bugfix/") || branch_hint.starts_with("hotfix/") {
        "fix"
    } else if branch_hint.starts_with("refactor/") {
        "refactor"
    } else if branch_hint.starts_with("perf/") {
        "perf"
    } else if branch_hint.starts_with("chore/") {
        "chore"
    } else if added > 0 && modified == 0 && deleted == 0 {
        "feat"
    } else if deleted > 0 && added == 0 && modified == 0 {
        "refactor"
    } else {
        "feat"
    };
    // Inspect a bounded diff snippet to extract changed symbols (functions/types/components)
    let mut symbols: Vec<String> = Vec::new();
    let diff_sample_paths: Vec<String> = files
        .iter()
        .filter_map(|f| f["path"].as_str().map(str::to_string))
        .take(6)
        .collect();
    if let Ok(detailed) = changes_with(cwd, true, Some(&diff_sample_paths)) {
        if let Some(arr) = detailed["files"].as_array() {
            for f in arr {
                let Some(diff) = f["diff"].as_str() else { continue };
                for line in diff.lines().take(240) {
                    let Some(body) = line.strip_prefix('+') else { continue };
                    if body.starts_with("++") {
                        continue;
                    }
                    let t = body.trim();
                    for kw in [
                        "pub async fn ", "pub fn ", "async fn ", "fn ",
                        "export async function ", "export function ", "export const ", "export class ",
                        "export interface ", "function ", "def ", "class ", "struct ", "enum ",
                    ] {
                        if let Some(rest) = t.strip_prefix(kw) {
                            let ident: String = rest
                                .chars()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect();
                            if ident.len() >= 3 && !symbols.contains(&ident) {
                                symbols.push(ident);
                                if symbols.len() >= 3 {
                                    break;
                                }
                            }
                        }
                    }
                    if symbols.len() >= 3 {
                        break;
                    }
                }
                if symbols.len() >= 3 {
                    break;
                }
            }
        }
    }
    let top_scope = scopes
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty() && s.len() <= 24);
    let prefix = match top_scope {
        Some(ref s) => format!("{kind}({s})"),
        None => kind.to_string(),
    };
    let multi_verb = if added > 0 && modified == 0 && deleted == 0 {
        "add"
    } else if deleted > 0 && added == 0 && modified == 0 {
        "remove"
    } else {
        "update"
    };
    let subject = if files.len() == 1 {
        let p = files[0]["path"].as_str().unwrap_or("file");
        let verb = match files[0]["status"].as_str().unwrap_or("M") {
            "A" | "?" | "new" => "add",
            "D" | "deleted" => "remove",
            _ => "update",
        };
        if !symbols.is_empty() {
            format!("{prefix}: {verb} {} in {p}", symbols.join(", "))
        } else {
            format!("{prefix}: {verb} {p}")
        }
    } else if !symbols.is_empty() {
        let sample: Vec<String> = file_names.into_iter().take(3).collect();
        format!("{prefix}: {multi_verb} {} ({})", symbols.join(", "), sample.join(", "))
    } else {
        let sample: Vec<String> = file_names.into_iter().take(3).collect();
        let tail = if files.len() > 3 {
            format!(" and {} more files", files.len() - 3)
        } else {
            String::new()
        };
        format!("{prefix}: {multi_verb} {}{tail}", sample.join(", "))
    };
    Ok(json!({ "message": subject, "files": files.len() }))
}

/// Delete a local branch (refusing if currently checked out in any worktree)
pub fn branch_delete(cwd: &str, branch: &str, force: bool) -> Result<Value> {
    let branch = branch.trim();
    if branch.is_empty() || branch.starts_with('-') {
        return Err(invalid_branch_name(branch));
    }
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    if git_ok(&root, &["check-ref-format", "--branch", branch]).is_err() {
        return Err(invalid_branch_name(branch));
    }
    let listed = worktrees_with(cwd, false)?;
    if listed["worktrees"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|w| w["branch"].as_str() == Some(branch)))
    {
        return Err(AppError::coded(
            error_codes::CONFLICT,
            "git.branchOccupiedByWorktree",
            format!("Branch '{branch}' is checked out in a worktree; switch or remove that worktree first"),
        )
        .param("branch", branch)
        .into());
    }
    let flag = if force { "-D" } else { "-d" };
    if let Err(e) = git_ok(&root, &["branch", flag, branch]) {
        let msg = e.to_string();
        if !force && (msg.contains("not fully merged") || msg.contains("git branch -D")) {
            return Err(branch_not_merged(branch));
        }
        return Err(e);
    }
    Ok(json!({ "branch": branch }))
}

/// Build a unified diff for an untracked file on disk (link target text for symlinks; empty for outside paths, binaries, or oversized files)
fn untracked_diff(root: &Path, can_root: Option<&Path>, path: &str) -> String {
    inspect_untracked_file_with(root, can_root, path, true, false).3
}

/// Working tree (including branch commits and untracked files) compared to `merge-base(base, HEAD)`
pub fn branch_diff(cwd: &str, base: Option<&str>, with_diff: bool, only: Option<&[String]>) -> Result<Value> {
    if let Some(o) = only {
        check_paths(o)?;
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "branch": "", "base": null, "mergeBase": null, "files": [] }));
    };
    let branch = git_ok(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_default()
        .trim()
        .to_string();
    let Some(_) = git_ok(&root, &["rev-parse", "--verify", "-q", "HEAD"]).ok() else {
        return Ok(json!({ "repo": root.display().to_string(), "branch": branch, "base": null, "mergeBase": null, "files": [] }));
    };
    let chosen_base = match base.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => {
            if b.starts_with('-') {
                return Err(invalid_base_ref(b));
            }
            b.to_string()
        }
        None => match detect_default_branch(&root) {
            Some(b) => b,
            None => return Ok(json!({ "repo": root.display().to_string(), "branch": branch, "base": null, "mergeBase": null, "files": [] })),
        },
    };
    let Ok(mb_raw) = git_ok(&root, &["merge-base", &chosen_base, "HEAD"]) else {
        return Ok(json!({ "repo": root.display().to_string(), "branch": branch, "base": chosen_base, "mergeBase": null, "files": [] }));
    };
    let merge_base = mb_raw.trim().to_string();
    if only.is_some_and(|o| o.is_empty()) {
        return Ok(json!({
            "repo": root.display().to_string(),
            "branch": branch,
            "base": chosen_base,
            "mergeBase": merge_base,
            "total": Value::Null,
            "files": [],
        }));
    }

    let mut num_args = vec!["diff", "--numstat", "-z", "--no-renames", &merge_base];
    let mut name_args = vec!["diff", "--name-status", "-z", "--no-renames", &merge_base];
    let mut ls_args = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    let lit: Vec<String> = only
        .filter(|p| !p.is_empty())
        .map(|paths| paths.iter().map(|p| literal_pathspec(p)).collect())
        .unwrap_or_default();
    if !lit.is_empty() {
        num_args.push("--");
        num_args.extend(lit.iter().map(String::as_str));
        name_args.push("--");
        name_args.extend(lit.iter().map(String::as_str));
        ls_args.push("--");
        ls_args.extend(lit.iter().map(String::as_str));
    }

    let mut stats = std::collections::HashMap::new();
    if let Ok(out) = git_ok(&root, &num_args) {
        for rec in out.split('\0').filter(|s| !s.is_empty()) {
            let mut it = rec.splitn(3, '\t');
            if let (Some(a), Some(d), Some(path)) = (it.next(), it.next(), it.next()) {
                stats.insert(path.to_string(), (a.parse::<u64>().ok(), d.parse::<u64>().ok()));
            }
        }
    }

    let mut entries: Vec<(String, String, bool)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let names = git_ok(&root, &name_args)?;
    let mut parts = names.split('\0').filter(|s| !s.is_empty());
    while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
        if seen.insert(path.to_string()) {
            entries.push((path.to_string(), code.to_string(), false));
        }
    }
    if let Ok(untracked) = git_ok(&root, &ls_args) {
        for path in untracked.split('\0').filter(|s| !s.is_empty()) {
            if seen.insert(path.to_string()) {
                entries.push((path.to_string(), "new".to_string(), true));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let root_canon = root.canonicalize().ok();
    let total = entries.len();
    let mut files = Vec::new();
    let mut counted = 0usize;
    for (path, code, is_untracked) in entries {
        if only.is_some_and(|o| !o.iter().any(|x| x == &path)) || files.len() >= STATUS_MAX {
            continue;
        }
        let diff = if !with_diff {
            String::new()
        } else if is_untracked {
            untracked_diff(&root, root_canon.as_deref(), &path)
        } else {
            let lit_path = literal_pathspec(&path);
            let d = git_ok(&root, &["diff", &merge_base, "--no-color", "--", &lit_path]).unwrap_or_default();
            if d.len() > DIFF_MAX { String::new() } else { d }
        };
        let (added, deleted) = if is_untracked {
            counted += 1;
            (if counted <= COUNT_MAX { count_lines(&root, root_canon.as_deref(), &path) } else { None }, Some(0))
        } else {
            stats.get(&path).copied().unwrap_or((None, None))
        };
        files.push(json!({
            "path": path,
            "status": code,
            "diff": diff,
            "added": added,
            "deleted": deleted,
        }));
    }

    Ok(json!({
        "repo": root.display().to_string(),
        "branch": branch,
        "base": chosen_base,
        "mergeBase": merge_base,
        "total": if only.is_none() && total > files.len() { Some(total) } else { None },
        "files": files,
    }))
}

pub(crate) fn is_safe_ref_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('-')
        && !s.contains("..")
        && !s.bytes().any(|b| {
            b < 0x20
                || b == 0x7f
                || b.is_ascii_whitespace()
                || matches!(
                    b,
                    b':' | b';' | b'|' | b'&' | b'$' | b'`' | b'(' | b')' | b'<' | b'>' | b'\\' | b'\'' | b'"' | b'*' | b'?' | b'['
                )
        })
}

fn parse_numstat_with_binary(out: &str) -> std::collections::HashMap<String, (Option<u64>, Option<u64>, bool)> {
    let mut m = std::collections::HashMap::new();
    for rec in out.split('\0').filter(|s| !s.is_empty()) {
        let mut it = rec.splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if a == "-" && d == "-" {
            m.insert(path.to_string(), (None, None, true));
        } else {
            m.insert(path.to_string(), (a.parse::<u64>().ok(), d.parse::<u64>().ok(), false));
        }
    }
    m
}

fn unescape_git_quoted(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((String::from_utf8_lossy(&out).into_owned(), &s[i + 1..]));
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'\\' => out.push(b'\\'),
                b'"' => out.push(b'"'),
                b't' => out.push(b'\t'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b'a' => out.push(0x07),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0c),
                b'v' => out.push(0x0b),
                b'0'..=b'7' => {
                    let mut val = (esc - b'0') as u16;
                    for _ in 0..2 {
                        if let Some(&next) = bytes.get(i + 1).filter(|&&c| (b'0'..=b'7').contains(&c)) {
                            val = (val << 3) | (next - b'0') as u16;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(val as u8);
                }
                other => out.push(other),
            }
            i += 1;
            continue;
        }
        out.push(b);
        i += 1;
    }
    None
}

/// Parse a `diff --git` header emitted with `--no-renames --src-prefix=a/ --dst-prefix=b/`.
fn parse_diff_git_header(line: &str) -> Option<String> {
    let trimmed = line.strip_suffix('\n').unwrap_or(line);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    let rest = trimmed.strip_prefix("diff --git ")?;
    if rest.starts_with('"') {
        let (left, after_left) = unescape_git_quoted(rest)?;
        let after_space = after_left.strip_prefix(' ')?;
        let (right, tail) = if after_space.starts_with('"') {
            unescape_git_quoted(after_space)?
        } else {
            (after_space.to_string(), "")
        };
        if !tail.is_empty() {
            return None;
        }
        let left_rel = left.strip_prefix("a/")?;
        let right_rel = right.strip_prefix("b/")?;
        return (left_rel == right_rel).then(|| right_rel.to_string());
    }
    if rest.len() >= 5 && rest.len() % 2 == 1 {
        let mid = rest.len() / 2;
        if rest.as_bytes()[mid] == b' ' {
            let left = &rest[..mid];
            let right = &rest[mid + 1..];
            if let (Some(l), Some(r)) = (left.strip_prefix("a/"), right.strip_prefix("b/")) {
                if l == r {
                    return Some(r.to_string());
                }
            }
        }
    }
    None
}

/// Read up to `cap` bytes of a line; longer lines are drained without allocating unbounded memory.
fn read_line_capped<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<(usize, bool)> {
    buf.clear();
    let mut total = 0usize;
    let mut truncated = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !truncated {
                if buf.len() + take <= cap {
                    buf.extend_from_slice(&chunk[..take]);
                } else {
                    truncated = true;
                    buf.clear();
                }
            }
            total += take;
            reader.consume(take);
            break;
        }
        let len = chunk.len();
        if !truncated {
            if buf.len() + len <= cap {
                buf.extend_from_slice(chunk);
            } else {
                truncated = true;
                buf.clear();
            }
        }
        total += len;
        reader.consume(len);
    }
    Ok((total, truncated))
}

/// Fetch unified diffs for many paths in chunked `git diff` subprocesses while streaming stdout and
/// discarding per-file payloads over `DIFF_MAX` so large files never blow memory.
fn batched_git_diffs(
    root: &Path,
    base_args: &[&str],
    paths: &[String],
    skip_paths: &HashSet<&str>,
) -> std::collections::HashMap<String, String> {
    use std::io::BufReader;

    let mut out = std::collections::HashMap::new();
    let mut lit: Vec<String> = Vec::new();
    for p in paths {
        if !skip_paths.contains(p.as_str()) {
            lit.push(literal_pathspec(p));
        }
    }
    if lit.is_empty() {
        return out;
    }
    let refs: Vec<&str> = lit.iter().map(String::as_str).collect();
    for chunk in chunk_paths(&refs) {
        let mut cmd = git_cmd(root, base_args);
        cmd.args([
            "--no-color",
            "--no-ext-diff",
            "--no-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--",
        ])
        .args(chunk)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else { continue };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.wait();
            continue;
        };
        let mut reader = BufReader::new(stdout);
        let mut line_buf = Vec::new();
        let mut cur_path: Option<String> = None;
        let mut cur_buf = String::new();
        let mut oversized = false;
        let mut read_err = false;
        loop {
            match read_line_capped(&mut reader, &mut line_buf, DIFF_MAX) {
                Ok((0, _)) => break,
                Ok((_, line_truncated)) => {
                    if !line_truncated && line_buf.starts_with(b"diff --git ") {
                        if let Some(prev) = cur_path.take() {
                            out.insert(prev, if oversized { String::new() } else { std::mem::take(&mut cur_buf) });
                        }
                        let header = String::from_utf8_lossy(&line_buf);
                        cur_path = parse_diff_git_header(&header);
                        cur_buf.clear();
                        oversized = false;
                        if cur_path.is_some() {
                            if header.len() <= DIFF_MAX {
                                cur_buf.push_str(&header);
                            } else {
                                oversized = true;
                            }
                        }
                    } else if cur_path.is_some() && !oversized {
                        if line_truncated {
                            oversized = true;
                            cur_buf.clear();
                            cur_buf.shrink_to_fit();
                        } else {
                            let s = String::from_utf8_lossy(&line_buf);
                            if cur_buf.len() + s.len() > DIFF_MAX {
                                oversized = true;
                                cur_buf.clear();
                                cur_buf.shrink_to_fit();
                            } else {
                                cur_buf.push_str(&s);
                            }
                        }
                    }
                }
                Err(_) => {
                    read_err = true;
                    break;
                }
            }
        }
        let success = child.wait().is_ok_and(|s| s.success());
        if !read_err && success {
            if let Some(prev) = cur_path.take() {
                out.insert(prev, if oversized { String::new() } else { cur_buf });
            }
        }
    }
    out
}

fn inspect_untracked_file_with(
    root: &Path,
    can_root: Option<&Path>,
    rel: &str,
    want_diff: bool,
    want_stats_when_oversized: bool,
) -> (Option<u64>, Option<u64>, bool, String) {
    use std::io::Read;
    let full = root.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return (None, None, false, String::new());
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&full).ok().map(|t| t.to_string_lossy().into_owned());
        let len = target.as_ref().map(|t| t.len() as u64);
        let diff = match target {
            Some(t) if want_diff && t.len() <= DIFF_MAX => {
                format!("--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,1 @@\n+{t}\n")
            }
            _ => String::new(),
        };
        return (Some(1), len, false, diff);
    }
    if !meta.is_file() {
        return (None, None, false, String::new());
    }
    let size = meta.len();
    if size as usize > DIFF_MAX && !want_stats_when_oversized {
        return (None, None, false, String::new());
    }
    let owned_root;
    let can_root = match can_root {
        Some(r) => r,
        None => {
            let Ok(r) = root.canonicalize() else {
                return (None, None, false, String::new());
            };
            owned_root = r;
            &owned_root
        }
    };
    let Ok(can_full) = full.canonicalize() else {
        return (None, None, false, String::new());
    };
    if !can_full.starts_with(can_root) {
        return (None, None, false, String::new());
    }
    if size as usize > DIFF_MAX {
        let is_bin = std::fs::File::open(&can_full)
            .ok()
            .map(|f| {
                let mut buf = Vec::with_capacity(8000);
                let _ = f.take(8000).read_to_end(&mut buf);
                buf.contains(&0)
            })
            .unwrap_or(false);
        return (None, Some(size), is_bin, String::new());
    }
    let Ok(b) = std::fs::read(&can_full) else {
        return (None, Some(size), false, String::new());
    };
    if b.len() > DIFF_MAX {
        let is_bin = b.iter().take(8000).any(|&c| c == 0);
        return (None, Some(size), is_bin, String::new());
    }
    if b.iter().take(8000).any(|&c| c == 0) {
        return (None, Some(size), true, String::new());
    }
    let n = b.iter().filter(|&&c| c == b'\n').count() + usize::from(b.last().is_some_and(|&c| c != b'\n'));
    let diff = if want_diff {
        let text = String::from_utf8_lossy(&b);
        let line_n = text.lines().count();
        let mut d = format!("--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_n} @@\n");
        for l in text.lines() {
            d.push('+');
            d.push_str(l);
            d.push('\n');
        }
        d
    } else {
        String::new()
    };
    (Some(n as u64), Some(size), false, diff)
}

fn empty_tree_oid(root: &Path) -> Result<String> {
    Ok(git_ok(root, &["hash-object", "-t", "tree", "--stdin"])?.trim().to_string())
}

fn diff_two_revs(
    root: &Path,
    base_oid: &str,
    end_oid: &str,
    with_diff: bool,
    only: Option<&[String]>,
) -> Result<(Option<usize>, Vec<Value>)> {
    if only.is_some_and(|o| o.is_empty()) {
        return Ok((None, Vec::new()));
    }
    let only_set: Option<HashSet<&str>> = only.map(|o| o.iter().map(String::as_str).collect());
    let lit_owned: Vec<String> = only
        .map(|paths| {
            let mut seen = HashSet::new();
            paths
                .iter()
                .filter(|p| seen.insert(p.as_str()))
                .map(|p| literal_pathspec(p))
                .collect()
        })
        .unwrap_or_default();

    let mut stats = std::collections::HashMap::new();
    let mut entries: Vec<(String, String)> = Vec::new();
    if only.is_some() {
        let refs: Vec<&str> = lit_owned.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        for chunk in chunk_paths(&refs) {
            let mut num_args = vec!["diff", "--numstat", "-z", "--no-renames", base_oid, end_oid, "--"];
            num_args.extend_from_slice(chunk);
            if let Ok(out) = git_ok(root, &num_args) {
                stats.extend(parse_numstat_with_binary(&out));
            }
            let mut name_args = vec!["diff", "--name-status", "-z", "--no-renames", base_oid, end_oid, "--"];
            name_args.extend_from_slice(chunk);
            let names = git_ok(root, &name_args)?;
            let mut parts = names.split('\0').filter(|s| !s.is_empty());
            while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
                if seen.insert(path.to_string()) {
                    entries.push((path.to_string(), code.to_string()));
                }
            }
        }
    } else {
        if let Ok(out) = git_ok(root, &["diff", "--numstat", "-z", "--no-renames", base_oid, end_oid]) {
            stats = parse_numstat_with_binary(&out);
        }
        let names = git_ok(root, &["diff", "--name-status", "-z", "--no-renames", base_oid, end_oid])?;
        let mut parts = names.split('\0').filter(|s| !s.is_empty());
        while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
            entries.push((path.to_string(), code.to_string()));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let total = entries.len();
    let mut selected: Vec<(String, String)> = Vec::new();
    for (path, code) in entries {
        if only_set.as_ref().is_some_and(|s| !s.contains(path.as_str())) {
            continue;
        }
        selected.push((path, code));
        if selected.len() >= STATUS_MAX {
            break;
        }
    }

    let mut diffs = if with_diff && !selected.is_empty() {
        let mut skip = HashSet::new();
        let selected_paths: Vec<String> = selected
            .iter()
            .map(|(p, _)| {
                if let Some((Some(a), Some(d), _)) = stats.get(p.as_str()) {
                    if a.saturating_add(*d) > (DIFF_MAX / 2) as u64 {
                        skip.insert(p.as_str());
                    }
                }
                p.clone()
            })
            .collect();
        batched_git_diffs(root, &["diff", base_oid, end_oid], &selected_paths, &skip)
    } else {
        std::collections::HashMap::new()
    };

    let mut files = Vec::with_capacity(selected.len());
    for (path, code) in selected {
        let diff = diffs.remove(&path).unwrap_or_default();
        let (added, deleted, binary) = stats.get(&path).copied().unwrap_or((None, None, false));
        files.push(json!({
            "path": path,
            "status": code,
            "diff": diff,
            "added": added,
            "deleted": deleted,
            "binary": binary,
            "size": Value::Null,
            "untracked": false,
            "staged": false,
        }));
    }
    let total_out = if only.is_none() && total > files.len() { Some(total) } else { None };
    Ok((total_out, files))
}

fn rev_commit_count(root: &Path, base_oid: &str, end_oid: &str) -> Option<u64> {
    git_ok(root, &["rev-list", "--count", &format!("{base_oid}..{end_oid}")])
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Resolve and list changed files/stats for cross-tool code review scopes (`uncommitted`, `branch`, `commits`, `range`)
pub fn review_scope(cwd: &str, params: &Value) -> Result<Value> {
    let only: Option<Vec<String>> = params["paths"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
    if let Some(o) = only.as_deref() {
        check_paths(o)?;
    }
    let with_diff = params["diff"].as_bool().unwrap_or(false);
    let mode = params["mode"].as_str().unwrap_or("uncommitted");
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "mode": mode, "files": [] }));
    };
    let repo = root.display().to_string();
    let branch = git_ok(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_default()
        .trim()
        .to_string();

    match mode {
        "uncommitted" => {
            let filter = match params["uncommittedFilter"].as_str().unwrap_or("all") {
                "tracked" => "tracked",
                "staged" => "staged",
                _ => "all",
            };
            if only.as_deref().is_some_and(|o| o.is_empty()) {
                return Ok(json!({
                    "repo": repo,
                    "mode": "uncommitted",
                    "uncommittedFilter": filter,
                    "branch": branch,
                    "counts": { "all": 0, "tracked": 0, "staged": 0 },
                    "total": Value::Null,
                    "files": [],
                }));
            }
            let only_set: Option<HashSet<&str>> = only
                .as_deref()
                .map(|o| o.iter().map(String::as_str).collect());
            let expanded_lit: Vec<String> = only
                .as_deref()
                .map(|paths| {
                    expand_staged_rename_paths(&root, paths)
                        .into_iter()
                        .map(|p| literal_pathspec(&p))
                        .collect()
                })
                .unwrap_or_default();

            let mut all_count = 0usize;
            let mut tracked_count = 0usize;
            let mut staged_count = 0usize;
            let mut entries: Vec<(String, Option<String>, String, bool, bool)> = Vec::new();
            let mut seen_entries: HashSet<(String, Option<String>)> = HashSet::new();

            let mut parse_status = |status: &str| {
                let mut it = status.split('\0').filter(|s| !s.is_empty());
                while let Some(entry) = it.next() {
                    if entry.len() < 4 {
                        continue;
                    }
                    let (xy, path) = entry.split_at(3);
                    let xy = &xy[..2];
                    if xy == "!!" {
                        continue;
                    }
                    let xb = xy.as_bytes()[0];
                    let yb = xy.as_bytes()[1];
                    let is_rename = xb == b'R' || yb == b'R';
                    let is_copy = xb == b'C' || yb == b'C';
                    let old_path = if is_rename || is_copy {
                        let orig = it.next();
                        if is_rename { orig.map(str::to_string) } else { None }
                    } else {
                        None
                    };
                    if !seen_entries.insert((path.to_string(), old_path.clone())) {
                        continue;
                    }
                    let is_untracked = xy == "??";
                    let is_staged = !is_untracked && xb != b' ';
                    all_count += 1;
                    if !is_untracked {
                        tracked_count += 1;
                    }
                    if is_staged {
                        staged_count += 1;
                    }
                    let keep = match filter {
                        "tracked" => !is_untracked,
                        "staged" => is_staged,
                        _ => true,
                    };
                    if keep {
                        let st = if is_untracked {
                            "new".to_string()
                        } else if filter == "staged" {
                            xy[..1].trim().to_string()
                        } else {
                            xy.trim().to_string()
                        };
                        entries.push((path.to_string(), old_path, st, is_untracked, is_staged));
                    }
                }
            };

            let refs: Vec<&str> = expanded_lit.iter().map(String::as_str).collect();
            let single_chunk = only.is_some() && chunk_paths(&refs).len() == 1;

            if single_chunk {
                let mut args = vec!["status", "--porcelain=v1", "-z", "-uall", "--"];
                args.extend_from_slice(&refs);
                let status = git_ok(&root, &args)?;
                parse_status(&status);
            } else {
                let status = git_ok(&root, &["status", "--porcelain=v1", "-z", "-uall"])?;
                parse_status(&status);
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));

            let has_head = git(&root, &["rev-parse", "--verify", "-q", "HEAD"])?.status.success();
            let empty_tree = if !has_head {
                empty_tree_oid(&root).unwrap_or_else(|_| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string())
            } else {
                String::new()
            };
            let diff_target = if filter == "staged" {
                "--cached"
            } else if has_head {
                "HEAD"
            } else {
                empty_tree.as_str()
            };
            let stats = if single_chunk {
                let mut args = vec!["diff", diff_target, "--numstat", "-z", "--no-renames", "--"];
                args.extend_from_slice(&refs);
                git_ok(&root, &args)
                    .map(|out| parse_numstat_with_binary(&out))
                    .unwrap_or_default()
            } else {
                let stats_out = git_ok(&root, &["diff", diff_target, "--numstat", "-z", "--no-renames"]).unwrap_or_default();
                parse_numstat_with_binary(&stats_out)
            };

            let total = entries.len();
            let mut selected = Vec::new();
            for item in entries {
                if only_set.as_ref().is_some_and(|s| {
                    !s.contains(item.0.as_str())
                        && item.1.as_deref().is_none_or(|old| !s.contains(old))
                }) {
                    continue;
                }
                selected.push(item);
                if selected.len() >= STATUS_MAX {
                    break;
                }
            }

            let mut batched_diffs = if with_diff && !selected.is_empty() {
                let mut skip = HashSet::new();
                let batch_paths: Vec<String> = selected
                    .iter()
                    .filter(|(_, old_path, st, is_untracked, _)| {
                        !is_untracked
                            && old_path.is_none()
                            && !matches!(st.as_str(), "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU")
                    })
                    .map(|(p, _, _, _, _)| {
                        if let Some((Some(a), Some(d), _)) = stats.get(p.as_str()) {
                            if a.saturating_add(*d) > (DIFF_MAX / 2) as u64 {
                                skip.insert(p.as_str());
                            }
                        }
                        p.clone()
                    })
                    .collect();
                batched_git_diffs(&root, &["diff", diff_target], &batch_paths, &skip)
            } else {
                std::collections::HashMap::new()
            };

            let root_canon = root.canonicalize().ok();
            let mut files = Vec::with_capacity(selected.len());
            let mut counted = 0usize;
            for (path, old_path, st, is_untracked, is_staged) in selected {
                counted += 1;
                let within_count = counted <= COUNT_MAX;
                let (added, deleted, size, binary, diff) = if is_untracked {
                    if within_count || with_diff {
                        let (lines, sz, bin, d) = inspect_untracked_file_with(
                            &root,
                            root_canon.as_deref(),
                            &path,
                            with_diff,
                            within_count,
                        );
                        if within_count {
                            (lines, Some(0), sz, bin, d)
                        } else {
                            (None, Some(0), None, false, d)
                        }
                    } else {
                        (None, Some(0), None, false, String::new())
                    }
                } else {
                    let (a, d, bin) = stats.get(&path).copied().unwrap_or((None, None, false));
                    let sz = if within_count {
                        std::fs::symlink_metadata(root.join(&path))
                            .ok()
                            .filter(|m| !m.file_type().is_symlink() && m.is_file())
                            .map(|m| m.len())
                    } else {
                        None
                    };
                    let df = if !with_diff {
                        String::new()
                    } else if let Some(df) = batched_diffs.remove(&path) {
                        df
                    } else if old_path.is_some()
                        || matches!(st.as_str(), "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU")
                    {
                        let mut args = vec!["diff", diff_target];
                        let lit_path = literal_pathspec(&path);
                        let lit_old = old_path.as_deref().map(literal_pathspec);
                        if let Some(ref old) = lit_old {
                            args.extend(["-M", "--no-color", "--", old.as_str(), lit_path.as_str()]);
                        } else {
                            args.extend(["--no-color", "--", lit_path.as_str()]);
                        }
                        let raw_d = git_ok(&root, &args).unwrap_or_default();
                        if raw_d.len() > DIFF_MAX { String::new() } else { raw_d }
                    } else {
                        String::new()
                    };
                    (a, d, sz, bin, df)
                };
                let mut item = json!({
                    "path": path,
                    "status": st,
                    "diff": diff,
                    "added": added,
                    "deleted": deleted,
                    "size": size,
                    "binary": binary,
                    "untracked": is_untracked,
                    "staged": is_staged,
                });
                if let Some(old) = old_path {
                    item["oldPath"] = json!(old);
                }
                files.push(item);
            }

            Ok(json!({
                "repo": repo,
                "mode": "uncommitted",
                "uncommittedFilter": filter,
                "branch": branch,
                "counts": {
                    "all": all_count,
                    "tracked": tracked_count,
                    "staged": staged_count,
                },
                "total": if only.is_none() && total > files.len() { Some(total) } else { None },
                "files": files,
            }))
        }
        "branch" => {
            let chosen_base = match params["base"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(b) => b.to_string(),
                None => match detect_default_branch(&root) {
                    Some(b) => b,
                    None => {
                        return Ok(json!({
                            "repo": repo,
                            "mode": "branch",
                            "branch": branch,
                            "files": [],
                            "error": "No available base branch found",
                            "errorDetail": ErrorDetail::new("git.noBaseBranchFound"),
                        }));
                    }
                },
            };
            let chosen_target = match params["target"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(t) => t.to_string(),
                None if !branch.is_empty() && branch != "HEAD" => branch.clone(),
                None => "HEAD".to_string(),
            };
            if !is_safe_ref_token(&chosen_base) {
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "files": [],
                    "error": format!("Branch or commit not found: {chosen_base}"),
                    "errorDetail": ErrorDetail::new("git.refNotFound").param("ref", chosen_base.as_str()),
                }));
            }
            if !is_safe_ref_token(&chosen_target) {
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "files": [],
                    "error": format!("Branch or commit not found: {chosen_target}"),
                    "errorDetail": ErrorDetail::new("git.refNotFound").param("ref", chosen_target.as_str()),
                }));
            }
            let Ok(base_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{chosen_base}^{{commit}}")]) else {
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "files": [],
                    "error": format!("Branch or commit not found: {chosen_base}"),
                    "errorDetail": ErrorDetail::new("git.refNotFound").param("ref", chosen_base.as_str()),
                }));
            };
            let base_oid = base_oid.trim().to_string();
            let Ok(target_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{chosen_target}^{{commit}}")]) else {
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "files": [],
                    "error": format!("Branch or commit not found: {chosen_target}"),
                    "errorDetail": ErrorDetail::new("git.refNotFound").param("ref", chosen_target.as_str()),
                }));
            };
            let target_oid = target_oid.trim().to_string();
            let target_is_head = chosen_target == "HEAD" || (!branch.is_empty() && branch != "HEAD" && chosen_target == branch);
            let include_uncommitted = params["includeUncommitted"].as_bool().unwrap_or(false) && target_is_head;
            let Ok(mb_raw) = git_ok(&root, &["merge-base", &base_oid, &target_oid]) else {
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "targetIsHead": target_is_head,
                    "includeUncommitted": include_uncommitted,
                    "files": [],
                    "error": "The two branches share no common ancestor",
                    "errorDetail": ErrorDetail::new("git.noCommonAncestor"),
                }));
            };
            let merge_base = mb_raw.trim().to_string();
            let commit_count = rev_commit_count(&root, &merge_base, &target_oid);

            if !include_uncommitted {
                let (total, files) = diff_two_revs(&root, &merge_base, &target_oid, with_diff, only.as_deref())?;
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "targetIsHead": target_is_head,
                    "includeUncommitted": false,
                    "mergeBase": merge_base,
                    "baseRev": merge_base,
                    "endRev": target_oid,
                    "commitCount": commit_count,
                    "total": total,
                    "files": files,
                }));
            }

            if only.as_deref().is_some_and(|o| o.is_empty()) {
                return Ok(json!({
                    "repo": repo,
                    "mode": "branch",
                    "branch": branch,
                    "base": chosen_base,
                    "target": chosen_target,
                    "targetIsHead": target_is_head,
                    "includeUncommitted": true,
                    "mergeBase": merge_base,
                    "baseRev": merge_base,
                    "endRev": Value::Null,
                    "commitCount": commit_count,
                    "total": Value::Null,
                    "files": [],
                }));
            }
            let only_set: Option<HashSet<&str>> = only
                .as_deref()
                .map(|o| o.iter().map(String::as_str).collect());
            let lit_owned: Vec<String> = only
                .as_deref()
                .map(|paths| {
                    let mut seen_lit = HashSet::new();
                    paths
                        .iter()
                        .filter(|p| seen_lit.insert(p.as_str()))
                        .map(|p| literal_pathspec(p))
                        .collect()
                })
                .unwrap_or_default();

            let mut stats = std::collections::HashMap::new();
            let mut entries: Vec<(String, String, bool)> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            if only.is_some() {
                let refs: Vec<&str> = lit_owned.iter().map(String::as_str).collect();
                for chunk in chunk_paths(&refs) {
                    let mut num_args = vec!["diff", "--numstat", "-z", "--no-renames", &merge_base, "--"];
                    num_args.extend_from_slice(chunk);
                    if let Ok(out) = git_ok(&root, &num_args) {
                        stats.extend(parse_numstat_with_binary(&out));
                    }
                    let mut name_args = vec!["diff", "--name-status", "-z", "--no-renames", &merge_base, "--"];
                    name_args.extend_from_slice(chunk);
                    let names = git_ok(&root, &name_args)?;
                    let mut parts = names.split('\0').filter(|s| !s.is_empty());
                    while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
                        if seen.insert(path.to_string()) {
                            entries.push((path.to_string(), code.to_string(), false));
                        }
                    }
                    let mut ls_args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
                    ls_args.extend_from_slice(chunk);
                    if let Ok(untracked) = git_ok(&root, &ls_args) {
                        for path in untracked.split('\0').filter(|s| !s.is_empty()) {
                            if seen.insert(path.to_string()) {
                                entries.push((path.to_string(), "new".to_string(), true));
                            }
                        }
                    }
                }
            } else {
                stats = git_ok(&root, &["diff", "--numstat", "-z", "--no-renames", &merge_base])
                    .map(|out| parse_numstat_with_binary(&out))
                    .unwrap_or_default();
                let names = git_ok(&root, &["diff", "--name-status", "-z", "--no-renames", &merge_base])?;
                let mut parts = names.split('\0').filter(|s| !s.is_empty());
                while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
                    if seen.insert(path.to_string()) {
                        entries.push((path.to_string(), code.to_string(), false));
                    }
                }
                if let Ok(untracked) = git_ok(&root, &["ls-files", "--others", "--exclude-standard", "-z"]) {
                    for path in untracked.split('\0').filter(|s| !s.is_empty()) {
                        if seen.insert(path.to_string()) {
                            entries.push((path.to_string(), "new".to_string(), true));
                        }
                    }
                }
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));

            let total = entries.len();
            let mut selected = Vec::new();
            for item in entries {
                if only_set.as_ref().is_some_and(|s| !s.contains(item.0.as_str())) {
                    continue;
                }
                selected.push(item);
                if selected.len() >= STATUS_MAX {
                    break;
                }
            }

            let mut batched_diffs = if with_diff && !selected.is_empty() {
                let mut skip = HashSet::new();
                let tracked_paths: Vec<String> = selected
                    .iter()
                    .filter(|(_, _, is_untracked)| !is_untracked)
                    .map(|(p, _, _)| {
                        if let Some((Some(a), Some(d), _)) = stats.get(p.as_str()) {
                            if a.saturating_add(*d) > (DIFF_MAX / 2) as u64 {
                                skip.insert(p.as_str());
                            }
                        }
                        p.clone()
                    })
                    .collect();
                batched_git_diffs(&root, &["diff", &merge_base], &tracked_paths, &skip)
            } else {
                std::collections::HashMap::new()
            };

            let root_canon = root.canonicalize().ok();
            let mut files = Vec::with_capacity(selected.len());
            let mut counted = 0usize;
            for (path, code, is_untracked) in selected {
                counted += 1;
                let within_count = counted <= COUNT_MAX;
                let (added, deleted, size, binary, diff) = if is_untracked {
                    if within_count || with_diff {
                        let (lines, sz, bin, d) = inspect_untracked_file_with(
                            &root,
                            root_canon.as_deref(),
                            &path,
                            with_diff,
                            within_count,
                        );
                        if within_count {
                            (lines, Some(0), sz, bin, d)
                        } else {
                            (None, Some(0), None, false, d)
                        }
                    } else {
                        (None, Some(0), None, false, String::new())
                    }
                } else {
                    let (a, d, bin) = stats.get(&path).copied().unwrap_or((None, None, false));
                    let sz = if within_count {
                        std::fs::symlink_metadata(root.join(&path))
                            .ok()
                            .filter(|m| !m.file_type().is_symlink() && m.is_file())
                            .map(|m| m.len())
                    } else {
                        None
                    };
                    let df = if with_diff {
                        batched_diffs.remove(&path).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    (a, d, sz, bin, df)
                };
                files.push(json!({
                    "path": path,
                    "status": code,
                    "diff": diff,
                    "added": added,
                    "deleted": deleted,
                    "size": size,
                    "binary": binary,
                    "untracked": is_untracked,
                    "staged": false,
                }));
            }

            Ok(json!({
                "repo": repo,
                "mode": "branch",
                "branch": branch,
                "base": chosen_base,
                "target": chosen_target,
                "targetIsHead": target_is_head,
                "includeUncommitted": true,
                "mergeBase": merge_base,
                "baseRev": merge_base,
                "endRev": Value::Null,
                "commitCount": commit_count,
                "total": if only.is_none() && total > files.len() { Some(total) } else { None },
                "files": files,
            }))
        }
        "commits" => {
            struct Meta {
                hash: String,
                short: String,
                parents: Vec<String>,
                author: String,
                time: i64,
                subject: String,
            }
            let raw_list: Vec<String> = params["commits"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).take(50).collect())
                .unwrap_or_default();
            if raw_list.is_empty() {
                return Ok(json!({
                    "repo": repo,
                    "mode": "commits",
                    "branch": branch,
                    "commits": [],
                    "contiguous": false,
                    "files": [],
                }));
            }
            let fmt = format!("--format=%H{FS}%h{FS}%P{FS}%an{FS}%at{FS}%s");
            let mut metas: Vec<Meta> = Vec::new();
            let mut seen_hashes = std::collections::HashSet::new();
            for raw in raw_list {
                if !is_safe_ref_token(&raw) {
                    return Ok(json!({
                        "repo": repo,
                        "mode": "commits",
                        "branch": branch,
                        "commits": [],
                        "files": [],
                        "error": format!("Commit not found: {raw}"),
                        "errorDetail": ErrorDetail::new("git.commitNotFound").param("commit", raw.as_str()),
                    }));
                }
                let Ok(full) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{raw}^{{commit}}")]) else {
                    return Ok(json!({
                        "repo": repo,
                        "mode": "commits",
                        "branch": branch,
                        "commits": [],
                        "files": [],
                        "error": format!("Commit not found: {raw}"),
                        "errorDetail": ErrorDetail::new("git.commitNotFound").param("commit", raw.as_str()),
                    }));
                };
                let full = full.trim().to_string();
                if !seen_hashes.insert(full.clone()) {
                    continue;
                }
                let info = git_ok(&root, &["log", "-1", &fmt, &full, "--"])?;
                let line = info.trim_end_matches(&['\n', '\r'][..]);
                let f: Vec<&str> = line.splitn(6, FS).collect();
                let [hash, short, parents, author, time, subject] = f[..] else {
                    return Err(AppError::i18n(
                        "git.parseCommitFailed",
                        format!("Failed to parse commit metadata: {full}"),
                    )
                    .param("commit", full)
                    .into());
                };
                metas.push(Meta {
                    hash: hash.to_string(),
                    short: short.to_string(),
                    parents: parents.split(' ').filter(|p| !p.is_empty()).map(str::to_string).collect(),
                    author: author.to_string(),
                    time: time.parse::<i64>().unwrap_or(0),
                    subject: subject.to_string(),
                });
            }

            let commits_json: Vec<Value> = metas
                .iter()
                .map(|m| {
                    json!({
                        "hash": m.hash,
                        "short": m.short,
                        "parents": m.parents,
                        "author": m.author,
                        "time": m.time,
                        "refs": [],
                        "subject": m.subject,
                    })
                })
                .collect();

            if metas.len() == 1 {
                let c = &metas[0];
                let base_oid = match c.parents.first() {
                    Some(p) => p.clone(),
                    None => empty_tree_oid(&root)?,
                };
                let (total, files) = diff_two_revs(&root, &base_oid, &c.hash, with_diff, only.as_deref())?;
                return Ok(json!({
                    "repo": repo,
                    "mode": "commits",
                    "branch": branch,
                    "commits": commits_json,
                    "contiguous": true,
                    "baseRev": base_oid,
                    "endRev": c.hash,
                    "total": total,
                    "files": files,
                }));
            }

            let by_hash: std::collections::HashMap<&str, &Meta> = metas.iter().map(|m| (m.hash.as_str(), m)).collect();
            let mut referenced_first_parents = std::collections::HashSet::new();
            for m in &metas {
                if let Some(p) = m.parents.first() {
                    if by_hash.contains_key(p.as_str()) {
                        referenced_first_parents.insert(p.as_str());
                    }
                }
            }
            let tips: Vec<&Meta> = metas.iter().filter(|m| !referenced_first_parents.contains(m.hash.as_str())).collect();
            let mut contiguous_pair: Option<(String, String)> = None;
            if tips.len() == 1 {
                let newest = tips[0];
                let mut visited = std::collections::HashSet::new();
                let mut cur = newest;
                loop {
                    if !visited.insert(cur.hash.as_str()) {
                        break;
                    }
                    let Some(fp) = cur.parents.first().and_then(|p| by_hash.get(p.as_str())).copied() else {
                        break;
                    };
                    cur = fp;
                }
                if visited.len() == metas.len() {
                    let base_oid = match cur.parents.first() {
                        Some(p) => p.clone(),
                        None => empty_tree_oid(&root)?,
                    };
                    contiguous_pair = Some((base_oid, newest.hash.clone()));
                }
            }

            if let Some((base_oid, end_oid)) = contiguous_pair {
                let (total, files) = diff_two_revs(&root, &base_oid, &end_oid, with_diff, only.as_deref())?;
                return Ok(json!({
                    "repo": repo,
                    "mode": "commits",
                    "branch": branch,
                    "commits": commits_json,
                    "contiguous": true,
                    "baseRev": base_oid,
                    "endRev": end_oid,
                    "total": total,
                    "files": files,
                }));
            }

            // Non-contiguous commits: aggregate per-commit changes oldest-to-newest
            let mut ordered: Vec<&Meta> = metas.iter().collect();
            ordered.sort_by(|a, b| {
                if a.time != b.time {
                    return a.time.cmp(&b.time);
                }
                if git(&root, &["merge-base", "--is-ancestor", &a.hash, &b.hash]).is_ok_and(|o| o.status.success()) {
                    std::cmp::Ordering::Less
                } else if git(&root, &["merge-base", "--is-ancestor", &b.hash, &a.hash]).is_ok_and(|o| o.status.success()) {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            });

            #[derive(Default)]
            struct Agg {
                status: String,
                added: Option<u64>,
                deleted: Option<u64>,
                binary: bool,
                diff: String,
            }
            let empty_tree = if ordered.iter().any(|c| c.parents.is_empty()) {
                Some(empty_tree_oid(&root)?)
            } else {
                None
            };
            let mut agg_map: std::collections::BTreeMap<String, Agg> = std::collections::BTreeMap::new();
            for c in ordered {
                let base_oid = c.parents.first().cloned().unwrap_or_else(|| empty_tree.clone().unwrap());
                let (_, c_files) = diff_two_revs(&root, &base_oid, &c.hash, with_diff, only.as_deref())?;
                for f in c_files {
                    let Some(p) = f["path"].as_str().map(str::to_string) else {
                        continue;
                    };
                    let st = f["status"].as_str().unwrap_or("M").to_string();
                    let a = f["added"].as_u64();
                    let d = f["deleted"].as_u64();
                    let bin = f["binary"].as_bool().unwrap_or(false);
                    let df = f["diff"].as_str().unwrap_or("");
                    let entry = agg_map.entry(p).or_default();
                    if entry.status.is_empty() {
                        entry.status = st;
                    } else if !(entry.status == "A" && st == "M") {
                        entry.status = st;
                    }
                    entry.added = match (entry.added, a) {
                        (Some(x), Some(y)) => Some(x.saturating_add(y)),
                        (Some(x), None) | (None, Some(x)) => Some(x),
                        (None, None) => None,
                    };
                    entry.deleted = match (entry.deleted, d) {
                        (Some(x), Some(y)) => Some(x.saturating_add(y)),
                        (Some(x), None) | (None, Some(x)) => Some(x),
                        (None, None) => None,
                    };
                    entry.binary |= bin;
                    if with_diff && !df.is_empty() && entry.diff.len() + df.len() <= DIFF_MAX {
                        if !entry.diff.is_empty() {
                            entry.diff.push('\n');
                        }
                        entry.diff.push_str(df);
                    }
                }
            }
            let total = agg_map.len();
            let mut files = Vec::new();
            for (path, agg) in agg_map.into_iter().take(STATUS_MAX) {
                files.push(json!({
                    "path": path,
                    "status": agg.status,
                    "diff": agg.diff,
                    "added": agg.added,
                    "deleted": agg.deleted,
                    "binary": agg.binary,
                    "size": Value::Null,
                    "untracked": false,
                    "staged": false,
                }));
            }

            Ok(json!({
                "repo": repo,
                "mode": "commits",
                "branch": branch,
                "commits": commits_json,
                "contiguous": false,
                "baseRev": Value::Null,
                "endRev": Value::Null,
                "total": if only.is_none() && total > files.len() { Some(total) } else { None },
                "files": files,
            }))
        }
        "range" => {
            let raw = params["range"].as_str().unwrap_or("").trim();
            if raw.is_empty() {
                return Ok(json!({
                    "repo": repo,
                    "mode": "range",
                    "branch": branch,
                    "rangeExpr": "",
                    "files": [],
                }));
            }
            let err_res = |msg: String, detail: ErrorDetail| {
                Ok(json!({
                    "repo": repo,
                    "mode": "range",
                    "branch": branch,
                    "rangeExpr": raw,
                    "files": [],
                    "error": msg,
                    "errorDetail": detail,
                }))
            };
            if raw.len() > 256 || raw.starts_with('-') {
                return err_res(
                    format!("Invalid range expression: {raw}"),
                    ErrorDetail::new("git.invalidRangeExpr").param("range", raw),
                );
            }
            let (base_oid, end_oid) = if let Some((left, right)) = raw.split_once("...") {
                let right = if right.is_empty() { "HEAD" } else { right };
                if left.is_empty() || !is_safe_ref_token(left) || !is_safe_ref_token(right) {
                    return err_res(
                        format!("Invalid range expression: {raw}"),
                        ErrorDetail::new("git.invalidRangeExpr").param("range", raw),
                    );
                }
                let Ok(l_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{left}^{{commit}}")]) else {
                    return err_res(
                        format!("Branch or commit not found: {left}"),
                        ErrorDetail::new("git.refNotFound").param("ref", left),
                    );
                };
                let Ok(r_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{right}^{{commit}}")]) else {
                    return err_res(
                        format!("Branch or commit not found: {right}"),
                        ErrorDetail::new("git.refNotFound").param("ref", right),
                    );
                };
                let l_oid = l_oid.trim().to_string();
                let r_oid = r_oid.trim().to_string();
                let Ok(mb) = git_ok(&root, &["merge-base", &l_oid, &r_oid]) else {
                    return err_res(
                        "The two branches share no common ancestor".to_string(),
                        ErrorDetail::new("git.noCommonAncestor"),
                    );
                };
                (mb.trim().to_string(), r_oid)
            } else if let Some((left, right)) = raw.split_once("..") {
                let right = if right.is_empty() { "HEAD" } else { right };
                if left.is_empty() || right.contains("..") || !is_safe_ref_token(left) || !is_safe_ref_token(right) {
                    return err_res(
                        format!("Invalid range expression: {raw}"),
                        ErrorDetail::new("git.invalidRangeExpr").param("range", raw),
                    );
                }
                let Ok(l_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{left}^{{commit}}")]) else {
                    return err_res(
                        format!("Branch or commit not found: {left}"),
                        ErrorDetail::new("git.refNotFound").param("ref", left),
                    );
                };
                let Ok(r_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{right}^{{commit}}")]) else {
                    return err_res(
                        format!("Branch or commit not found: {right}"),
                        ErrorDetail::new("git.refNotFound").param("ref", right),
                    );
                };
                (l_oid.trim().to_string(), r_oid.trim().to_string())
            } else {
                if !is_safe_ref_token(raw) {
                    return err_res(
                        format!("Invalid range expression: {raw}"),
                        ErrorDetail::new("git.invalidRangeExpr").param("range", raw),
                    );
                }
                let Ok(end_oid) = git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{raw}^{{commit}}")]) else {
                    return err_res(
                        format!("Commit not found: {raw}"),
                        ErrorDetail::new("git.commitNotFound").param("commit", raw),
                    );
                };
                let end_oid = end_oid.trim().to_string();
                let base_oid = match git_ok(&root, &["rev-parse", "--verify", "-q", &format!("{end_oid}^1")]) {
                    Ok(p) => p.trim().to_string(),
                    Err(_) => empty_tree_oid(&root)?,
                };
                (base_oid, end_oid)
            };

            let (total, files) = diff_two_revs(&root, &base_oid, &end_oid, with_diff, only.as_deref())?;
            let commit_count = rev_commit_count(&root, &base_oid, &end_oid);
            Ok(json!({
                "repo": repo,
                "mode": "range",
                "branch": branch,
                "rangeExpr": raw,
                "baseRev": base_oid,
                "endRev": end_oid,
                "commitCount": commit_count,
                "total": total,
                "files": files,
            }))
        }
        _ => Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "git.unsupportedReviewMode",
            format!("Unsupported review scope mode: {mode}"),
        )
        .param("mode", mode)
        .into()),
    }
}

/// RAII guard for a temporary `GIT_INDEX_FILE` so checkpoints never touch the repository's real `.git/index`
struct TempIndex(std::path::PathBuf);

impl TempIndex {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("yi-ckpt-idx-{}", uuid::Uuid::new_v4().simple()));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }

    fn as_str(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Build a git tree OID representing the current working tree (tracked + non-ignored untracked files)
/// without touching the repository's real `.git/index`. Returns `None` if untracked files exceed safety caps.
fn write_working_tree(root: &Path) -> Result<Option<String>> {
    if let Ok(untracked) = git_ok(root, &["ls-files", "--others", "--exclude-standard", "-z"]) {
        let mut count = 0usize;
        let mut bytes = 0u64;
        for rel in untracked.split('\0').filter(|s| !s.is_empty()) {
            count += 1;
            if count > CHECKPOINT_MAX_UNTRACKED_FILES {
                return Ok(None);
            }
            if let Ok(meta) = std::fs::symlink_metadata(root.join(rel)) {
                if meta.is_file() {
                    bytes = bytes.saturating_add(meta.len());
                    if bytes > CHECKPOINT_MAX_UNTRACKED_BYTES {
                        return Ok(None);
                    }
                }
            }
        }
    }
    let tmp = TempIndex::new();
    let idx = tmp.as_str();
    let env = [("GIT_INDEX_FILE", idx.as_str())];
    if git(root, &["rev-parse", "--verify", "-q", "HEAD"])?.status.success() {
        let _ = git_env(root, &["read-tree", "HEAD"], &env)?;
    }
    let add = git_env(root, &["add", "-A", "--", "."], &env)?;
    if !add.status.success() {
        bail!("{}", String::from_utf8_lossy(&add.stderr).trim());
    }
    let tree = git_env_ok(root, &["write-tree"], &env)?.trim().to_string();
    Ok(Some(tree))
}

/// Capture the current working tree (including non-ignored untracked files) into a hidden git ref
/// under `refs/yi/checkpoints/<sid>/<name>`. Returns `Ok(None)` for non-git directories or oversized untracked trees.
pub fn capture_checkpoint(cwd: &str, ref_name: &str) -> Result<Option<String>> {
    if !is_valid_checkpoint_ref(ref_name) {
        return Err(invalid_checkpoint_ref(ref_name));
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(None);
    };
    let Some(tree) = write_working_tree(&root)? else {
        return Ok(None);
    };
    let commit_env = [
        ("GIT_AUTHOR_NAME", "Yi Console"),
        ("GIT_AUTHOR_EMAIL", "checkpoint@yi-console.local"),
        ("GIT_COMMITTER_NAME", "Yi Console"),
        ("GIT_COMMITTER_EMAIL", "checkpoint@yi-console.local"),
    ];
    let commit = git_env_ok(&root, &["commit-tree", &tree, "-m", "yi-checkpoint"], &commit_env)?
        .trim()
        .to_string();
    git_ok(&root, &["update-ref", ref_name, &commit])?;
    Ok(Some(tree))
}

/// Capture the current dirty working tree (staged, unstaged, and non-ignored untracked files)
/// as a real parented commit (`-p HEAD`) suitable as a base ref for an isolated Worker worktree.
/// Returns `Ok(None)` when the working tree matches `HEAD^{tree}` cleanly (no snapshot commit needed).
pub fn capture_parented_snapshot_commit(cwd: &str, message: &str) -> Result<Option<String>> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let head = git_ok(&root, &["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .map(|s| s.trim().to_string())
        .map_err(|_| anyhow::anyhow!("Repository has no HEAD commit yet; commit once before using `working_tree` snapshot"))?;
    let head_tree = git_ok(&root, &["rev-parse", "--verify", "-q", "HEAD^{tree}"])?
        .trim()
        .to_string();
    let Some(tree) = write_working_tree(&root)? else {
        bail!(
            "Working tree has too many or oversized untracked files to capture a `working_tree` snapshot; use `workspaceSource: \"head\"` or clean large untracked files"
        );
    };
    if tree == head_tree {
        return Ok(None);
    }
    let commit_env = [
        ("GIT_AUTHOR_NAME", "Yi Console"),
        ("GIT_AUTHOR_EMAIL", "collab-snapshot@yi-console.local"),
        ("GIT_COMMITTER_NAME", "Yi Console"),
        ("GIT_COMMITTER_EMAIL", "collab-snapshot@yi-console.local"),
    ];
    let commit = git_env_ok(
        &root,
        &["commit-tree", &tree, "-p", &head, "-m", message],
        &commit_env,
    )?
    .trim()
    .to_string();
    Ok(Some(commit))
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabDiffFile {
    pub path: String,
    pub status: String,
    pub added: u64,
    pub deleted: u64,
    pub binary: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabDiffResult {
    pub base_ref: String,
    pub files: Vec<CollabDiffFile>,
    pub files_changed: usize,
    pub total_added: u64,
    pub total_deleted: u64,
    pub patch: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabApplyConflict {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabApplyResult {
    pub applied: bool,
    pub dry_run: bool,
    pub base_ref: String,
    pub files_applied: Vec<String>,
    pub files_deleted: Vec<String>,
    pub conflicts: Vec<CollabApplyConflict>,
}

struct RawDiffEntry {
    old_mode: String,
    new_mode: String,
    old_oid: String,
    new_oid: String,
    status: String,
    path: String,
}

fn parse_raw_diff_z(bytes: &[u8]) -> Vec<RawDiffEntry> {
    let mut entries = Vec::new();
    let mut parts = bytes.split(|&b| b == 0);
    while let Some(meta) = parts.next() {
        if meta.is_empty() {
            continue;
        }
        let Some(path_bytes) = parts.next() else {
            break;
        };
        let meta_str = String::from_utf8_lossy(meta);
        let meta_str = meta_str.trim_start_matches(':');
        let fields: Vec<&str> = meta_str.split_whitespace().collect();
        if fields.len() < 5 {
            continue;
        }
        entries.push(RawDiffEntry {
            old_mode: fields[0].to_string(),
            new_mode: fields[1].to_string(),
            old_oid: fields[2].to_string(),
            new_oid: fields[3].to_string(),
            status: fields[4].chars().next().map(|c| c.to_string()).unwrap_or_default(),
            path: String::from_utf8_lossy(path_bytes).into_owned(),
        });
    }
    entries
}

fn resolve_worker_delta_trees(wt_cwd: &str, base_ref: &str) -> Result<(std::path::PathBuf, String, String)> {
    let wt_dir = crate::paths::expand(wt_cwd);
    let wt_root = repo_root(&wt_dir).ok_or_else(not_git_repo)?;
    let base_tree = git_ok(&wt_root, &["rev-parse", "--verify", "-q", &format!("{base_ref}^{{tree}}")])
        .map(|s| s.trim().to_string())
        .map_err(|_| anyhow::anyhow!("Cannot resolve base ref `{base_ref}` in worktree `{wt_cwd}`"))?;
    let worker_tree = write_working_tree(&wt_root)?
        .ok_or_else(|| anyhow::anyhow!("Worker worktree has too many or oversized untracked files to compute diff"))?;
    Ok((wt_root, base_tree, worker_tree))
}

fn read_git_blob_bytes(repo: &Path, oid: &str) -> Result<Vec<u8>> {
    let out = git(repo, &["cat-file", "blob", oid])?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// Compute a Worker worktree's pure incremental diff against `base_ref` (including uncommitted edits
/// and new untracked files in the Worker worktree, excluding parent pre-existing uncommitted files).
pub fn collab_worker_diff(wt_cwd: &str, base_ref: &str, max_patch_chars: usize) -> Result<CollabDiffResult> {
    let (wt_root, base_tree, worker_tree) = resolve_worker_delta_trees(wt_cwd, base_ref)?;
    let raw_out = git(
        &wt_root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--raw",
            "-z",
            "--no-renames",
            &base_tree,
            &worker_tree,
        ],
    )?;
    if !raw_out.status.success() {
        bail!("{}", String::from_utf8_lossy(&raw_out.stderr).trim());
    }
    let raw_entries = parse_raw_diff_z(&raw_out.stdout);

    let num_out = git(
        &wt_root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--numstat",
            "-z",
            "--no-renames",
            &base_tree,
            &worker_tree,
        ],
    )?;
    let mut stats_by_path: std::collections::HashMap<String, (u64, u64, bool)> = std::collections::HashMap::new();
    if num_out.status.success() {
        for rec in num_out.stdout.split(|&b| b == 0) {
            if rec.is_empty() {
                continue;
            }
            let s = String::from_utf8_lossy(rec);
            let mut cols = s.splitn(3, '\t');
            let (Some(a), Some(d), Some(p)) = (cols.next(), cols.next(), cols.next()) else {
                continue;
            };
            if a == "-" || d == "-" {
                stats_by_path.insert(p.to_string(), (0, 0, true));
            } else {
                stats_by_path.insert(
                    p.to_string(),
                    (a.parse().unwrap_or(0), d.parse().unwrap_or(0), false),
                );
            }
        }
    }

    let mut files = Vec::with_capacity(raw_entries.len());
    let mut total_added = 0u64;
    let mut total_deleted = 0u64;
    for e in raw_entries {
        let (added, deleted, binary) = stats_by_path.remove(&e.path).unwrap_or((0, 0, false));
        total_added += added;
        total_deleted += deleted;
        files.push(CollabDiffFile {
            path: e.path,
            status: e.status,
            added,
            deleted,
            binary,
        });
    }

    let patch_out = git(
        &wt_root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--no-renames",
            "--unified=3",
            &base_tree,
            &worker_tree,
        ],
    )?;
    if !patch_out.status.success() {
        bail!("{}", String::from_utf8_lossy(&patch_out.stderr).trim());
    }
    let full_patch = String::from_utf8_lossy(&patch_out.stdout);
    let cap = max_patch_chars.clamp(1_000, 200_000);
    let mut patch = String::new();
    let mut truncated = false;
    for (i, ch) in full_patch.chars().enumerate() {
        if i >= cap {
            truncated = true;
            break;
        }
        patch.push(ch);
    }

    let files_changed = files.len();
    Ok(CollabDiffResult {
        base_ref: base_ref.to_string(),
        files,
        files_changed,
        total_added,
        total_deleted,
        patch,
        truncated,
    })
}

/// Apply a Worker worktree's pure incremental delta (`base_ref -> worker_tree`, including uncommitted
/// new files) into `target_cwd` via atomic file-level 3-way merge (`git merge-file -p`):
/// - NEVER touches `target_cwd`'s `.git/index` (user's staged changes stay 100% intact).
/// - Preserves user's unstaged edits in `target_cwd` (3-way merging non-overlapping edits cleanly).
/// - Atomic all-or-nothing on conflict: if any file conflicts, ZERO files are written to `target_cwd`.
pub fn collab_apply_three_way(
    target_cwd: &str,
    wt_cwd: &str,
    base_ref: &str,
    dry_run: bool,
) -> Result<CollabApplyResult> {
    let target_dir = crate::paths::expand(target_cwd);
    let target_root = repo_root(&target_dir).ok_or_else(not_git_repo)?;
    let (wt_root, base_tree, worker_tree) = resolve_worker_delta_trees(wt_cwd, base_ref)?;

    let raw_out = git(
        &wt_root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--raw",
            "-z",
            "--no-renames",
            &base_tree,
            &worker_tree,
        ],
    )?;
    if !raw_out.status.success() {
        bail!("{}", String::from_utf8_lossy(&raw_out.stderr).trim());
    }
    let entries = parse_raw_diff_z(&raw_out.stdout);
    if entries.is_empty() {
        return Ok(CollabApplyResult {
            applied: false,
            dry_run,
            base_ref: base_ref.to_string(),
            files_applied: vec![],
            files_deleted: vec![],
            conflicts: vec![],
        });
    }

    enum PlannedOp {
        Write { rel: String, bytes: Vec<u8>, executable: bool },
        Delete { rel: String },
    }

    struct MergeScratchDir(std::path::PathBuf);
    impl MergeScratchDir {
        fn new() -> Result<Self> {
            let dir = std::env::temp_dir().join(format!(
                "yi-collab-merge-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for MergeScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let mut plan: Vec<PlannedOp> = Vec::new();
    let mut conflicts: Vec<CollabApplyConflict> = Vec::new();
    let tmp_dir = MergeScratchDir::new()?;
    let canon_target_root = target_root
        .canonicalize()
        .unwrap_or_else(|_| target_root.clone());

    let traverses_symlink_or_escapes = |rel: &str| -> bool {
        let mut cur = target_root.clone();
        let mut deepest_existing = target_root.clone();
        for comp in Path::new(rel).components() {
            cur.push(comp);
            match cur.symlink_metadata() {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return true;
                    }
                    deepest_existing = cur.clone();
                }
                Err(_) => break,
            }
        }
        match deepest_existing.canonicalize() {
            Ok(canon) => !canon.starts_with(&canon_target_root),
            Err(_) => false,
        }
    };

    for e in entries {
        if check_paths(&[e.path.clone()]).is_err() {
            conflicts.push(CollabApplyConflict {
                path: e.path,
                reason: "Rejected unsafe relative path".into(),
            });
            continue;
        }
        if matches!(e.old_mode.as_str(), "120000" | "160000")
            || matches!(e.new_mode.as_str(), "120000" | "160000")
        {
            conflicts.push(CollabApplyConflict {
                path: e.path,
                reason: "Symlink or submodule changes require manual merge".into(),
            });
            continue;
        }

        let target_path = target_root.join(&e.path);
        if traverses_symlink_or_escapes(&e.path) {
            conflicts.push(CollabApplyConflict {
                path: e.path,
                reason: "Target path or parent directory is a symlink outside target repository; refusing write".into(),
            });
            continue;
        }
        let target_bytes = match std::fs::read(&target_path) {
            Ok(b) => Some(b),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                conflicts.push(CollabApplyConflict {
                    path: e.path,
                    reason: format!("Failed to read target file: {err}"),
                });
                continue;
            }
        };

        let is_zero = |oid: &str| oid.bytes().all(|b| b == b'0');
        let base_bytes = if is_zero(&e.old_oid) {
            None
        } else {
            Some(read_git_blob_bytes(&wt_root, &e.old_oid)?)
        };
        let worker_bytes = if is_zero(&e.new_oid) {
            None
        } else {
            Some(read_git_blob_bytes(&wt_root, &e.new_oid)?)
        };
        let executable = e.new_mode == "100755";
        #[cfg(unix)]
        let target_exec = std::fs::metadata(&target_path)
            .map(|m| {
                use std::os::unix::fs::PermissionsExt;
                m.permissions().mode() & 0o111 != 0
            })
            .unwrap_or(false);
        #[cfg(not(unix))]
        let target_exec = executable;

        match (base_bytes, worker_bytes, target_bytes) {
            // Worker added file
            (None, Some(w), None) => plan.push(PlannedOp::Write { rel: e.path, bytes: w, executable }),
            (None, Some(w), Some(t)) => {
                if t != w {
                    conflicts.push(CollabApplyConflict {
                        path: e.path,
                        reason: "File was independently created in both target and Worker".into(),
                    });
                } else if target_exec != executable {
                    plan.push(PlannedOp::Write { rel: e.path, bytes: w, executable });
                }
            }
            // Worker deleted file
            (Some(_), None, None) => {}
            (Some(b), None, Some(t)) => {
                if t == b {
                    plan.push(PlannedOp::Delete { rel: e.path });
                } else {
                    conflicts.push(CollabApplyConflict {
                        path: e.path,
                        reason: "Target modified file that Worker deleted".into(),
                    });
                }
            }
            // Worker modified file
            (Some(_), Some(_), None) => {
                conflicts.push(CollabApplyConflict {
                    path: e.path,
                    reason: "Target deleted file that Worker modified".into(),
                });
            }
            (Some(b), Some(w), Some(t)) => {
                if t == w {
                    if target_exec != executable {
                        plan.push(PlannedOp::Write { rel: e.path, bytes: w, executable });
                    }
                } else if t == b {
                    plan.push(PlannedOp::Write { rel: e.path, bytes: w, executable });
                } else if b.contains(&0) || w.contains(&0) || t.contains(&0) {
                    conflicts.push(CollabApplyConflict {
                        path: e.path,
                        reason: "Binary file modified in both target and Worker".into(),
                    });
                } else {
                    let f_cur = tmp_dir.path().join("cur");
                    let f_base = tmp_dir.path().join("base");
                    let f_other = tmp_dir.path().join("other");
                    std::fs::write(&f_cur, &t)?;
                    std::fs::write(&f_base, &b)?;
                    std::fs::write(&f_other, &w)?;
                    let merged = git(
                        &target_root,
                        &[
                            "merge-file",
                            "-p",
                            &f_cur.to_string_lossy(),
                            &f_base.to_string_lossy(),
                            &f_other.to_string_lossy(),
                        ],
                    )?;
                    if merged.status.code() == Some(0) {
                        plan.push(PlannedOp::Write {
                            rel: e.path,
                            bytes: merged.stdout,
                            executable,
                        });
                    } else {
                        conflicts.push(CollabApplyConflict {
                            path: e.path,
                            reason: "Overlapping 3-way merge conflict with target working tree".into(),
                        });
                    }
                }
            }
            (None, None, _) => {}
        }
    }

    if !conflicts.is_empty() || dry_run {
        let mut would_write = Vec::new();
        let mut would_delete = Vec::new();
        for op in &plan {
            match op {
                PlannedOp::Write { rel, .. } => would_write.push(rel.clone()),
                PlannedOp::Delete { rel } => would_delete.push(rel.clone()),
            }
        }
        return Ok(CollabApplyResult {
            applied: false,
            dry_run,
            base_ref: base_ref.to_string(),
            files_applied: if conflicts.is_empty() { would_write } else { vec![] },
            files_deleted: if conflicts.is_empty() { would_delete } else { vec![] },
            conflicts,
        });
    }

    // Commit phase: zero conflicts, write cleanly without touching `.git/index`!
    let mut files_applied = Vec::new();
    let mut files_deleted = Vec::new();
    for op in plan {
        match op {
            PlannedOp::Write { rel, bytes, executable } => {
                let dst = target_root.join(&rel);
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&dst, &bytes)?;
                #[cfg(unix)]
                if let Ok(meta) = std::fs::metadata(&dst) {
                    use std::os::unix::fs::PermissionsExt;
                    let mut perms = meta.permissions();
                    let next_mode = if executable {
                        perms.mode() | 0o111
                    } else {
                        perms.mode() & !0o111
                    };
                    if next_mode != perms.mode() {
                        perms.set_mode(next_mode);
                        let _ = std::fs::set_permissions(&dst, perms);
                    }
                }
                #[cfg(not(unix))]
                let _ = executable;
                files_applied.push(rel);
            }
            PlannedOp::Delete { rel } => {
                let dst = target_root.join(&rel);
                if dst.exists() {
                    std::fs::remove_file(&dst)?;
                }
                files_deleted.push(rel);
            }
        }
    }

    Ok(CollabApplyResult {
        applied: true,
        dry_run: false,
        base_ref: base_ref.to_string(),
        files_applied,
        files_deleted,
        conflicts: vec![],
    })
}

/// Exact `(files_changed, added_lines, deleted_lines)` between two checkpoint refs, optionally restricted to `only` paths
pub fn diff_stat_refs_filtered(cwd: &str, base_ref: &str, end_ref: &str, only: Option<&[String]>) -> Result<(u32, u64, u64)> {
    if let Some(o) = only {
        check_paths(o)?;
    }
    if !is_valid_checkpoint_ref(base_ref) {
        return Err(invalid_checkpoint_ref(base_ref));
    }
    if !is_valid_checkpoint_ref(end_ref) {
        return Err(invalid_checkpoint_ref(end_ref));
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok((0, 0, 0));
    };
    let mut args = vec!["diff", "--numstat", "-z", "--no-renames", base_ref, end_ref];
    let lit: Vec<String> = only
        .filter(|p| !p.is_empty())
        .map(|paths| paths.iter().map(|p| literal_pathspec(p)).collect())
        .unwrap_or_default();
    if !lit.is_empty() {
        args.push("--");
        args.extend(lit.iter().map(String::as_str));
    }
    let out = git_ok(&root, &args)?;
    let mut files = 0u32;
    let mut added = 0u64;
    let mut deleted = 0u64;
    for rec in out.split('\0').filter(|s| !s.is_empty()) {
        let mut it = rec.splitn(3, '\t');
        if let (Some(a), Some(d), Some(_path)) = (it.next(), it.next(), it.next()) {
            files = files.saturating_add(1);
            added = added.saturating_add(a.parse::<u64>().unwrap_or(0));
            deleted = deleted.saturating_add(d.parse::<u64>().unwrap_or(0));
        }
    }
    Ok((files, added, deleted))
}

/// Exact `(files_changed, added_lines, deleted_lines)` between two checkpoint refs
pub fn diff_stat_refs(cwd: &str, base_ref: &str, end_ref: &str) -> Result<(u32, u64, u64)> {
    diff_stat_refs_filtered(cwd, base_ref, end_ref, None)
}

/// Diff between two hidden checkpoint refs (`base_ref..end_ref`), used by the per-turn Diff view
pub fn ref_diff(cwd: &str, base_ref: &str, end_ref: &str, with_diff: bool, only: Option<&[String]>) -> Result<Value> {
    if let Some(o) = only {
        check_paths(o)?;
    }
    if !is_valid_checkpoint_ref(base_ref) {
        return Err(invalid_checkpoint_ref(base_ref));
    }
    if !is_valid_checkpoint_ref(end_ref) {
        return Err(invalid_checkpoint_ref(end_ref));
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Ok(json!({ "repo": null, "baseRef": base_ref, "endRef": end_ref, "files": [] }));
    };
    if !git(&root, &["rev-parse", "--verify", "-q", &format!("{base_ref}^{{commit}}")])?.status.success()
        || !git(&root, &["rev-parse", "--verify", "-q", &format!("{end_ref}^{{commit}}")])?.status.success()
    {
        return Ok(json!({ "repo": root.display().to_string(), "baseRef": base_ref, "endRef": end_ref, "missing": true, "files": [] }));
    }

    if only.is_some_and(|o| o.is_empty()) {
        return Ok(json!({
            "repo": root.display().to_string(),
            "baseRef": base_ref,
            "endRef": end_ref,
            "total": Value::Null,
            "files": [],
        }));
    }

    let mut num_args = vec!["diff", "--numstat", "-z", "--no-renames", base_ref, end_ref];
    let mut name_args = vec!["diff", "--name-status", "-z", "--no-renames", base_ref, end_ref];
    let lit: Vec<String> = only
        .filter(|p| !p.is_empty())
        .map(|paths| paths.iter().map(|p| literal_pathspec(p)).collect())
        .unwrap_or_default();
    if !lit.is_empty() {
        num_args.push("--");
        num_args.extend(lit.iter().map(String::as_str));
        name_args.push("--");
        name_args.extend(lit.iter().map(String::as_str));
    }

    let mut stats = std::collections::HashMap::new();
    if let Ok(out) = git_ok(&root, &num_args) {
        for rec in out.split('\0').filter(|s| !s.is_empty()) {
            let mut it = rec.splitn(3, '\t');
            if let (Some(a), Some(d), Some(path)) = (it.next(), it.next(), it.next()) {
                stats.insert(path.to_string(), (a.parse::<u64>().ok(), d.parse::<u64>().ok()));
            }
        }
    }

    let mut entries: Vec<(String, String)> = Vec::new();
    let names = git_ok(&root, &name_args)?;
    let mut parts = names.split('\0').filter(|s| !s.is_empty());
    while let (Some(code), Some(path)) = (parts.next(), parts.next()) {
        let mapped = if code == "A" { "new" } else { code };
        entries.push((path.to_string(), mapped.to_string()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let total = entries.len();
    let mut files = Vec::new();
    for (path, code) in entries {
        if only.is_some_and(|o| !o.iter().any(|x| x == &path)) || files.len() >= STATUS_MAX {
            continue;
        }
        let diff = if !with_diff {
            String::new()
        } else {
            let lit_path = literal_pathspec(&path);
            let d = git_ok(&root, &["diff", base_ref, end_ref, "--no-color", "--", &lit_path]).unwrap_or_default();
            if d.len() > DIFF_MAX { String::new() } else { d }
        };
        let (added, deleted) = stats.get(&path).copied().unwrap_or((None, None));
        files.push(json!({
            "path": path,
            "status": code,
            "diff": diff,
            "added": added,
            "deleted": deleted,
        }));
    }

    Ok(json!({
        "repo": root.display().to_string(),
        "baseRef": base_ref,
        "endRef": end_ref,
        "total": if only.is_none() && total > files.len() { Some(total) } else { None },
        "files": files,
    }))
}

/// Restore working-tree files back to a hidden checkpoint ref (`refs/yi/checkpoints/...`) without mutating
/// `.git/index`, `HEAD`, or gitignored files.
///
/// When `only_paths` is `Some`, only paths in that slice are touched (used when multiple sessions share a directory).
/// Returns the number of files restored or removed.
pub fn restore_checkpoint(cwd: &str, base_ref: &str, only_paths: Option<&[String]>) -> Result<u32> {
    if !is_valid_checkpoint_ref(base_ref) {
        return Err(invalid_checkpoint_ref(base_ref));
    }
    if let Some(o) = only_paths {
        check_paths(o)?;
        if o.is_empty() {
            return Ok(0);
        }
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return Err(AppError::coded(error_codes::NOT_FOUND, "git.notRepo", "Not a Git repository").into());
    };
    if !git(&root, &["rev-parse", "--verify", "-q", &format!("{base_ref}^{{commit}}")])?
        .status
        .success()
    {
        return Err(AppError::coded(
            error_codes::NOT_FOUND,
            "rewind.checkpointMissing",
            format!("Checkpoint snapshot is no longer available: {base_ref}"),
        )
        .into());
    }
    let Some(cur_tree) = write_working_tree(&root)? else {
        return Err(AppError::coded(
            error_codes::CONFLICT,
            "rewind.tooManyUntracked",
            "Too many untracked files to restore checkpoint safely",
        )
        .into());
    };

    let mut diff_args = vec!["diff", "--name-status", "-z", "--no-renames", base_ref, &cur_tree];
    let lit: Vec<String> = only_paths
        .filter(|p| !p.is_empty())
        .map(|paths| paths.iter().map(|p| literal_pathspec(p)).collect())
        .unwrap_or_default();
    if !lit.is_empty() {
        diff_args.push("--");
        diff_args.extend(lit.iter().map(String::as_str));
    }
    let names = git_ok(&root, &diff_args)?;
    let mut to_delete: Vec<String> = Vec::new();
    let mut to_checkout: Vec<String> = Vec::new();
    let mut parts = names.split('\0').filter(|s| !s.is_empty());
    while let (Some(code), Some(rel)) = (parts.next(), parts.next()) {
        if let Some(only) = only_paths {
            if !only.iter().any(|p| p == rel) {
                continue;
            }
        }
        if code == "A" {
            // File did not exist in `base_ref`; remove it from the working tree
            to_delete.push(rel.to_string());
        } else {
            // Modified, deleted, or type-changed relative to `base_ref`: restore exact blob from `base_ref`
            to_checkout.push(rel.to_string());
        }
    }

    let root_canon = root.canonicalize().unwrap_or_else(|_| root.clone());
    let mut changed = 0u32;

    // Delete files/dirs that did not exist in `base_ref` FIRST so file-vs-directory type collisions
    // (e.g. a file replaced by a directory of the same name) never block `git checkout-index`.
    for rel in &to_delete {
        if rel.is_empty() || Path::new(rel).is_absolute() || rel.split(['/', '\\']).any(|c| c == "..") {
            continue;
        }
        // Reject any intermediate symlink parent component that could escape the repository root
        let mut cursor = root.clone();
        let mut escaped = false;
        let comps: Vec<&str> = rel.split(['/', '\\']).filter(|c| !c.is_empty()).collect();
        for comp in comps.iter().take(comps.len().saturating_sub(1)) {
            cursor.push(comp);
            if let Ok(m) = std::fs::symlink_metadata(&cursor) {
                if is_symlink_or_reparse(&m) {
                    escaped = true;
                    break;
                }
            }
        }
        if escaped {
            continue;
        }
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            if let Ok(pc) = parent.canonicalize() {
                if !pc.starts_with(&root_canon) {
                    continue;
                }
            }
        }
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.is_dir() && !is_symlink_or_reparse(&meta) {
                let _ = std::fs::remove_dir_all(&full);
            } else {
                let _ = remove_file_readonly_retry(&full);
            }
            changed = changed.saturating_add(1);
            // Prune empty ancestor directories up to repo root
            let mut cur = full.parent();
            while let Some(parent) = cur {
                if parent == root || !parent.starts_with(&root) {
                    break;
                }
                if std::fs::remove_dir(parent).is_err() {
                    break;
                }
                cur = parent.parent();
            }
        }
    }

    if !to_checkout.is_empty() {
        // Also clear any conflicting directory where `base_ref` expects a regular file (or vice versa)
        for rel in &to_checkout {
            if rel.is_empty() || Path::new(rel).is_absolute() || rel.split(['/', '\\']).any(|c| c == "..") {
                continue;
            }
            let full = root.join(rel);
            if let Ok(meta) = std::fs::symlink_metadata(&full) {
                if meta.is_dir() && !is_symlink_or_reparse(&meta) {
                    if let Ok(fc) = full.canonicalize() {
                        if fc.starts_with(&root_canon) && fc != root_canon {
                            let _ = std::fs::remove_dir_all(&full);
                        }
                    }
                }
            }
        }
        let tmp = TempIndex::new();
        let idx = tmp.as_str();
        let env = [("GIT_INDEX_FILE", idx.as_str())];
        git_env_ok(&root, &["read-tree", base_ref], &env)?;
        // Stream NUL-delimited paths to `git checkout-index -f -z --stdin` so arbitrary filenames and large sets stay safe
        let mut stdin_buf = Vec::new();
        for p in &to_checkout {
            stdin_buf.extend_from_slice(p.as_bytes());
            stdin_buf.push(0);
        }
        let out = git_stdin(&root, &["checkout-index", "-f", "-z", "--stdin"], &env, &stdin_buf)?;
        if !out.status.success() {
            bail!(
                "git checkout-index failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        changed = changed.saturating_add(to_checkout.len() as u32);
    }

    Ok(changed)
}

/// Delete a single hidden checkpoint ref if it exists
pub fn delete_ref(cwd: &str, ref_name: &str) {
    if !is_valid_checkpoint_ref(ref_name) {
        return;
    }
    let dir = crate::paths::expand(cwd);
    if let Some(root) = repo_root(&dir) {
        let _ = git(&root, &["update-ref", "-d", ref_name]);
    }
}

/// Delete a batch of hidden checkpoint refs in one `git update-ref --stdin` call
pub fn delete_refs(cwd: &str, ref_names: &[String]) {
    let valid: Vec<&str> = ref_names.iter().map(String::as_str).filter(|r| is_valid_checkpoint_ref(r)).collect();
    if valid.is_empty() {
        return;
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return;
    };
    let mut script = String::new();
    for r in valid {
        script.push_str("delete ");
        script.push_str(r);
        script.push('\n');
    }
    let _ = git_stdin(&root, &["update-ref", "--stdin"], &[], script.as_bytes());
}

/// Delete all hidden checkpoint refs belonging to a session (`refs/yi/checkpoints/<sid>/*`)
pub fn delete_session_checkpoints(cwd: &str, sid: &str) {
    if sid.is_empty() || !sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return;
    }
    let dir = crate::paths::expand(cwd);
    let Some(root) = repo_root(&dir) else {
        return;
    };
    let prefix = format!("{CHECKPOINT_PREFIX}{sid}/");
    let Ok(out) = git_ok(&root, &["for-each-ref", "--format=%(refname)", &prefix]) else {
        return;
    };
    let refs: Vec<String> = out.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    if !refs.is_empty() {
        delete_refs(cwd, &refs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktrees_live_under_the_root_and_only_there_can_be_removed() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("my repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        let root = d.path().join("wt");
        let cwd = repo.to_string_lossy().to_string();
        assert!(worktree_add(&root, &cwd, "../x", None, None).is_err());
        assert!(worktree_add(&root, &cwd, "t1", Some("--bad"), None).is_err());
        let r = worktree_add(&root, &cwd, "t1", None, None).unwrap();
        let path = r["path"].as_str().unwrap().to_string();
        assert_eq!(r["branch"], "tmp/t1");
        assert!(Path::new(&path).join("a.txt").exists());
        assert!(Path::new(&path).starts_with(&root));
        // The same name again is refused
        assert!(worktree_add(&root, &cwd, "t1", Some("feat/other"), None).is_err());
        // The repo itself is not under the root
        assert!(worktree_remove(&root, &cwd, false, false).is_err());
        worktree_remove(&root, &path, false, true).unwrap();
        assert!(!Path::new(&path).exists());
        assert!(git_ok(&repo, &["branch", "--list", "tmp/t1"]).unwrap().trim().is_empty());
    }

    #[test]
    fn session_worktree_env_detect_and_clean_check() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        run(&repo, &["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join(".gitignore"), ".env*\nnode_modules/\n").unwrap();
        std::fs::write(repo.join("src.txt"), "hello\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);

        run(&repo, &["checkout", "-qb", "feat/v2"]);
        std::fs::write(repo.join("v2.txt"), "v2\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "feat v2"]);
        run(&repo, &["checkout", "-q", "main"]);

        // Ignored .env and node_modules should carry over into the session worktree without dirtying git status
        std::fs::write(repo.join(".env.local"), "TOKEN=abc\n").unwrap();
        std::fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        std::fs::write(repo.join("node_modules/pkg/index.js"), "module.exports = 1;\n").unwrap();

        let wt_root = d.path().join("wt");
        let main_cwd = repo.to_string_lossy().to_string();
        assert!(detect_existing_worktree(&main_cwd).is_none());

        // Spawn from explicit base branch `feat/v2` (uses temporary `tmp/*` placeholder when no explicit branch is given)
        let (wt_path, wt) = worktree_add_session(&wt_root, &main_cwd, "s1", None, None, Some("feat/v2"), false).unwrap();
        assert_eq!(wt.branch, "tmp/s1");
        assert_eq!(wt.base_branch.as_deref(), Some("feat/v2"));
        assert!(Path::new(&wt_path).join("v2.txt").exists());
        assert!(Path::new(&wt_path).join(".env.local").exists());
        assert!(Path::new(&wt_path).join("node_modules/pkg/index.js").exists());
        assert!(git_ok(Path::new(&wt_path), &["status", "--porcelain"]).unwrap().trim().is_empty());
        assert!(worktree_is_clean_and_merged(&wt_path, &wt));

        let detected = detect_existing_worktree(&wt_path).unwrap();
        assert_eq!(detected.branch, "tmp/s1");
        assert_eq!(detected.base_branch.as_deref(), Some("main"));

        // Uncommitted changes must block automatic cleanup
        std::fs::write(Path::new(&wt_path).join("src.txt"), "dirty\n").unwrap();
        assert!(!worktree_is_clean_and_merged(&wt_path, &wt));

        // Ahead commits with a clean working tree must ALSO block automatic cleanup
        run(Path::new(&wt_path), &["add", "src.txt"]);
        run(Path::new(&wt_path), &["commit", "-qm", "wt work"]);
        assert!(!worktree_is_clean_and_merged(&wt_path, &wt));

        // Explicit removal cleans directory + temp branch without touching main repo's node_modules
        assert!(worktree_remove_best_effort(&wt_root, &wt_path, true, true));
        assert!(!Path::new(&wt_path).exists());
        assert!(git_ok(&repo, &["branch", "--list", "tmp/s1"]).unwrap().trim().is_empty());
        assert!(repo.join("node_modules/pkg/index.js").exists());
    }

    #[test]
    fn branch_naming_prefix_slug_and_parse_helpers() {
        assert_eq!(format_temporary_worktree_branch("amber-fox"), "tmp/amber-fox");
        assert_eq!(format_temporary_worktree_branch("tmp/amber-fox"), "tmp/amber-fox");
        assert_eq!(format_temporary_worktree_branch("/kyoto/"), "tmp/kyoto");

        let def = yi_proto::DaemonSettings::default();
        assert!(effective_session_auto_rename(&def));
        assert!(effective_allow_ai_session_rename(&def));
        assert!(effective_allow_ai_worktree_rename(&def));
        assert_eq!(effective_session_naming_prompt(&def), DEFAULT_SESSION_NAMING_PROMPT);
        assert_eq!(effective_worktree_naming_prompt(&def), DEFAULT_WORKTREE_NAMING_PROMPT);

        let custom_prompts = yi_proto::DaemonSettings {
            session_auto_rename: Some(false),
            allow_ai_session_rename: Some(false),
            allow_ai_worktree_rename: Some(true),
            session_naming_prompt: Some("  Always use English title  ".into()),
            worktree_naming_prompt: Some("Use team/feat/<slug>".into()),
            ..Default::default()
        };
        assert!(!effective_session_auto_rename(&custom_prompts));
        assert!(!effective_allow_ai_session_rename(&custom_prompts));
        assert!(effective_allow_ai_worktree_rename(&custom_prompts));
        assert_eq!(effective_session_naming_prompt(&custom_prompts), "Always use English title");
        assert_eq!(effective_worktree_naming_prompt(&custom_prompts), "Use team/feat/<slug>");

        // Legacy fallback: allow_ai_worktree_rename inherits allow_ai_session_rename when unset
        let legacy_dis = yi_proto::DaemonSettings {
            allow_ai_session_rename: Some(false),
            ..Default::default()
        };
        assert!(!effective_allow_ai_worktree_rename(&legacy_dis));

        let en_prompt = "Fix white screen when deleting AI review side chat";
        let en_branch = derive_semantic_branch(en_prompt).unwrap();
        assert!(en_branch.starts_with("fix/white-screen"), "{en_branch}");
        assert!(is_strong_ascii_branch(en_prompt, &en_branch));

        assert_eq!(
            derive_semantic_branch("Bugfix login timeout").as_deref(),
            Some("fix/login-timeout")
        );
        assert_eq!(
            derive_semantic_branch("Implement SideChatTab branch rename").as_deref(),
            Some("feat/sidechattab-branch-rename")
        );
        assert_eq!(
            derive_semantic_branch("Optimize history import speed").as_deref(),
            Some("refactor/history-import-speed")
        );
        assert_eq!(
            derive_semantic_branch("Document relay handshake").as_deref(),
            Some("docs/relay-handshake")
        );
        assert_eq!(
            derive_semantic_branch("Startup crash on Windows").as_deref(),
            Some("fix/startup-crash-windows")
        );

        let zh_prompt = "排查删除 ai 审阅旁路后白屏的问题";
        if let Some(zh_branch) = derive_semantic_branch(zh_prompt) {
            assert!(!is_strong_ascii_branch(zh_prompt, &zh_branch));
        }
        let zh_mixed = "新增 SideChatTab 分支重命名功能";
        let zh_mixed_branch = derive_semantic_branch(zh_mixed).unwrap();
        assert_eq!(zh_mixed_branch, "sidechattab");
        assert!(!is_strong_ascii_branch(zh_mixed, &zh_mixed_branch));

        // Semantic prefixes (feat/, fix/, custom prefixes) are preserved intact
        assert_eq!(
            parse_generated_branch_name("```text\nfeat/fix-worktree-rename\n```"),
            Some("feat/fix-worktree-rename".to_string())
        );
        assert_eq!(
            parse_generated_branch_name("`fix/login-timeout`"),
            Some("fix/login-timeout".to_string())
        );
        assert_eq!(
            parse_generated_branch_name("feat/PROJ-123-add-oauth"),
            Some("feat/PROJ-123-add-oauth".to_string())
        );
        assert_eq!(
            parse_generated_branch_name("`add-dark-mode`"),
            Some("add-dark-mode".to_string())
        );
        assert_eq!(parse_generated_branch_name("ok"), None);
        assert_eq!(parse_generated_branch_name("feat/"), None);
        assert_eq!(parse_generated_branch_name("release/"), None);
        assert_eq!(parse_generated_branch_name("team/feat/"), None);
        assert_eq!(parse_generated_branch_name("/feat/leading"), None);
        assert_eq!(parse_generated_branch_name("feat//double"), None);
        assert_eq!(parse_generated_branch_name("HEAD"), None);
        assert_eq!(parse_generated_branch_name("head"), None);
        assert_eq!(parse_generated_branch_name("feat/../escape"), None);
        assert_eq!(parse_generated_branch_name("feat/foo.lock"), None);
        // 80-char truncation landing right on `.lock` must still be rejected
        let lock_at_80 = format!("feat/{}.lock-extra", "a".repeat(70));
        assert_eq!(parse_generated_branch_name(&lock_at_80), None);

        // Opening and closing <yi-session-naming> tags inside custom prompts are escaped to protect prefix/suffix block boundaries
        let injected_prompt = yi_proto::DaemonSettings {
            session_naming_prompt: Some("Keep <yi-session-naming> <YI-SESSION-NAMING> short </yi-session-naming> and </YI-SESSION-NAMING> safe".into()),
            worktree_naming_prompt: Some("Use <yi-session-naming> team/feat </yi-session-naming>".into()),
            ..Default::default()
        };
        assert!(has_custom_worktree_naming_prompt(&injected_prompt));
        assert!(!has_custom_worktree_naming_prompt(&def));
        let esc_s = effective_session_naming_prompt(&injected_prompt);
        assert!(!esc_s.to_ascii_lowercase().contains("<yi-session-naming>"), "{esc_s}");
        assert!(!esc_s.to_ascii_lowercase().contains("</yi-session-naming>"), "{esc_s}");
        let esc_w = effective_worktree_naming_prompt(&injected_prompt);
        assert!(!esc_w.to_ascii_lowercase().contains("<yi-session-naming>"), "{esc_w}");
        assert!(!esc_w.to_ascii_lowercase().contains("</yi-session-naming>"), "{esc_w}");
    }

    #[test]
    fn codename_styles_and_collision_avoidance() {
        let def = yi_proto::DaemonSettings::default();
        assert_eq!(effective_worktree_codename_style(&def), yi_proto::WorktreeCodenameStyle::Nature);
        assert_eq!(effective_worktree_naming_mode(&def), yi_proto::WorktreeNamingMode::Mcp);
        assert!(effective_allow_ai_session_rename(&def));
        assert!(effective_allow_ai_worktree_rename(&def));

        let legacy_off = yi_proto::DaemonSettings { worktree_auto_rename: Some(false), ..Default::default() };
        assert_eq!(effective_worktree_naming_mode(&legacy_off), yi_proto::WorktreeNamingMode::Off);
        let explicit_mode = yi_proto::DaemonSettings {
            worktree_auto_rename: Some(false),
            worktree_naming_mode: Some(yi_proto::WorktreeNamingMode::BackgroundCli),
            ..Default::default()
        };
        assert_eq!(effective_worktree_naming_mode(&explicit_mode), yi_proto::WorktreeNamingMode::BackgroundCli);

        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let wt_root = d.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);
        let repo = main_repo_root(&repo).unwrap();

        let cwd = repo.to_string_lossy().to_string();
        let nature1 = pick_worktree_codename(&wt_root, &cwd, "11111111-1111-1111-1111-111111111111", yi_proto::WorktreeCodenameStyle::Nature);
        assert!(nature1.contains('-') && safe_name(&nature1), "{nature1}");
        // Colliding folder and branch forces a distinct second codename
        std::fs::create_dir_all(worktree_repo_dir(&wt_root, &repo).join(&nature1)).unwrap();
        let nature2 = pick_worktree_codename(&wt_root, &cwd, "11111111-1111-1111-1111-111111111111", yi_proto::WorktreeCodenameStyle::Nature);
        assert_ne!(nature2, nature1);
        assert!(safe_name(&nature2), "{nature2}");

        let city1 = pick_worktree_codename(&wt_root, &cwd, "22222222-2222-2222-2222-222222222222", yi_proto::WorktreeCodenameStyle::City);
        assert!(CITY_NAMES.contains(&city1.as_str()), "{city1}");
        run(&repo, &["branch", &format!("tmp/{city1}")]);
        let city2 = pick_worktree_codename(&wt_root, &cwd, "22222222-2222-2222-2222-222222222222", yi_proto::WorktreeCodenameStyle::City);
        assert_ne!(city2, city1);

        let sid1 = pick_worktree_codename(&wt_root, &cwd, "33333333-3333-3333-3333-333333333333", yi_proto::WorktreeCodenameStyle::ShortId);
        assert_eq!(sid1, "s-33333333");
        run(&repo, &["branch", "tmp/s-33333333"]);
        let sid2 = pick_worktree_codename(&wt_root, &cwd, "33333333-3333-3333-3333-333333333333", yi_proto::WorktreeCodenameStyle::ShortId);
        assert_eq!(sid2, "s-33333333-2");

        let sanitized = sanitize_worktree_folder_name(&wt_root, &cwd, "feat/my-branch").unwrap();
        assert_eq!(sanitized, "feat-my-branch");
        std::fs::create_dir_all(worktree_repo_dir(&wt_root, &repo).join("feat-my-branch")).unwrap();
        assert_eq!(sanitize_worktree_folder_name(&wt_root, &cwd, "feat/my-branch").as_deref(), Some("feat-my-branch-2"));
    }

    #[test]
    fn rename_branch_and_collision_resolution_in_worktree() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);

        run(&repo, &["branch", "feat/taken"]);
        run(&repo, &["branch", "feat/nested/child"]);
        assert_eq!(resolve_available_branch_name(&repo, "feat/taken").unwrap(), "feat/taken-2");
        assert_eq!(resolve_available_branch_name(&repo, "feat/nested").unwrap(), "feat/nested-2");

        // Parent ref blocks nested child -> flattens `/` to `-`
        run(&repo, &["branch", "topic"]);
        assert_eq!(resolve_available_branch_name(&repo, "topic/sub").unwrap(), "topic-sub");

        let wt_root = d.path().join("wt");
        let (wt_path, wt) = worktree_add_session(&wt_root, &repo.to_string_lossy(), "s-1111", None, None, None, true).unwrap();
        assert_eq!(wt.branch, "tmp/s-1111");
        assert!(wt.temporary_branch);

        // Invalid branch name rejected
        assert!(rename_branch(&wt_path, None, "--bad", false).is_err());
        assert!(rename_branch(&wt_path, None, "bad branch", false).is_err());
        // Manual collision / hierarchy conflicts rejected when resolve_collision = false
        assert!(rename_branch(&wt_path, None, "feat/taken", false).is_err());
        assert!(rename_branch(&wt_path, None, "feat/nested", false).is_err());
        assert!(rename_branch(&wt_path, None, "topic/sub", false).is_err());

        // No-op same name returns changed: false
        let same = rename_branch(&wt_path, None, "tmp/s-1111", false).unwrap();
        assert_eq!(same["changed"], false);

        // Collision-resolving auto-rename picks suffixed branch
        let auto = rename_branch(&wt_path, Some("tmp/s-1111"), "feat/taken", true).unwrap();
        assert_eq!(auto["oldBranch"], "tmp/s-1111");
        assert_eq!(auto["branch"], "feat/taken-2");
        assert_eq!(auto["changed"], true);
        assert_eq!(current_branch(Path::new(&wt_path)).as_deref(), Some("feat/taken-2"));

        // Manual rename moves to custom branch cleanly without changing directory
        let manual = rename_branch(&wt_path, None, "feat/custom-name", false).unwrap();
        assert_eq!(manual["oldBranch"], "feat/taken-2");
        assert_eq!(manual["branch"], "feat/custom-name");
        assert_eq!(current_branch(Path::new(&wt_path)).as_deref(), Some("feat/custom-name"));

        // Detached HEAD refuses implicit rename
        run(Path::new(&wt_path), &["checkout", "--detach", "HEAD"]);
        assert!(rename_branch(&wt_path, None, "feat/any", false).is_err());
    }

    #[test]
    fn changes_discard_commit() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(p.join("a.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        std::fs::write(p.join("a.txt"), "2\n").unwrap();
        std::fs::write(p.join("b.txt"), "new\n").unwrap();
        let cwd = p.display().to_string();
        let c = changes(&cwd).unwrap();
        let files = c["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f["path"] == "b.txt" && f["status"] == "new"));
        let fast = changes_with(&cwd, false, None).unwrap();
        let fast = fast["files"].as_array().unwrap();
        assert!(fast.iter().all(|f| f["diff"] == ""));
        // Line counts come back even without diffs: a.txt changed one line (+1 -1), b.txt is a new one-line file
        let a = fast.iter().find(|f| f["path"] == "a.txt").unwrap();
        assert_eq!((a["added"].as_u64(), a["deleted"].as_u64()), (Some(1), Some(1)));
        let b = fast.iter().find(|f| f["path"] == "b.txt").unwrap();
        assert_eq!((b["added"].as_u64(), b["deleted"].as_u64()), (Some(1), Some(0)));
        let one = changes_with(&cwd, true, Some(&["a.txt".to_string()])).unwrap();
        let one = one["files"].as_array().unwrap();
        assert_eq!(one.len(), 1);
        assert!(one[0]["diff"].as_str().unwrap().contains("+2"));
        assert!(files.iter().any(|f| f["path"] == "a.txt" && f["diff"].as_str().unwrap().contains("+2")));
        commit(&cwd, &["b.txt".into()], "add b").unwrap();
        discard(&cwd, &["a.txt".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "1\n");
        assert_eq!(changes(&cwd).unwrap()["files"].as_array().unwrap().len(), 0);
        assert!(discard(&cwd, &["../x".into()]).is_err());
    }

    #[test]
    fn blob_at_revisions() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::create_dir(p.join("src")).unwrap();
        std::fs::write(p.join("src/a.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "first"]);
        std::fs::write(p.join("src/a.txt"), "two\n").unwrap();
        std::fs::write(p.join("bin.dat"), [0u8, 1, 2]).unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "second"]);
        let cwd = p.display().to_string();
        let head = git_ok(p, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        let first = git_ok(p, &["rev-parse", "HEAD^"]).unwrap().trim().to_string();

        assert_eq!(blob(&cwd, "src/a.txt", "HEAD").unwrap()["text"], "two\n");
        assert_eq!(blob(&cwd, "src/a.txt", &format!("{head}^")).unwrap()["text"], "one\n");
        // Windows-style separators are accepted on Windows; elsewhere `\` is part of the file name
        if cfg!(windows) {
            assert_eq!(blob(&cwd, "src\\a.txt", &first).unwrap()["text"], "one\n");
        } else {
            assert_eq!(blob(&cwd, "src\\a.txt", &first).unwrap()["exists"], false);
        }
        // Added in the second commit: missing in its parent; a root commit has no parent at all
        assert_eq!(blob(&cwd, "bin.dat", &format!("{head}^")).unwrap()["exists"], false);
        assert_eq!(blob(&cwd, "src/a.txt", &format!("{first}^")).unwrap()["exists"], false);
        assert_eq!(blob(&cwd, "bin.dat", "HEAD").unwrap()["binary"], true);
        assert!(blob(&cwd, "../x", "HEAD").is_err());
        assert!(blob(&cwd, "src/a.txt", "HEAD; rm").is_err());
        assert!(blob(&cwd, "src/a.txt", "--output=x").is_err());
    }

    #[test]
    fn log_and_show() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        let cwd = p.display().to_string();
        // No commits yet: empty history, not an error
        assert_eq!(log(&cwd, 0, 10).unwrap()["commits"].as_array().unwrap().len(), 0);
        std::fs::write(p.join("a.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "first"]);
        std::fs::write(p.join("a.txt"), "1\n2\n").unwrap();
        std::fs::write(p.join("b.txt"), "b\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "second\n\nbody line"]);

        let l = log(&cwd, 0, 1).unwrap();
        let c = l["commits"].as_array().unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["subject"], "second");
        assert_eq!(l["more"], true);
        let l2 = log(&cwd, 1, 10).unwrap();
        assert_eq!(l2["commits"][0]["subject"], "first");
        assert_eq!(l2["more"], false);

        let head = c[0]["hash"].as_str().unwrap();
        let s = show(&cwd, head, None).unwrap();
        assert_eq!(s["message"], "second\n\nbody line");
        let files = s["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        let a = files.iter().find(|f| f["path"] == "a.txt").unwrap();
        assert_eq!((a["status"].as_str(), a["added"].as_u64(), a["deleted"].as_u64()), (Some("M"), Some(1), Some(0)));
        assert!(files.iter().any(|f| f["path"] == "b.txt" && f["status"] == "A"));
        assert!(files.iter().all(|f| f["diff"] == ""));
        let one = show(&cwd, head, Some(&["a.txt".to_string()])).unwrap();
        assert_eq!(one["files"].as_array().unwrap().len(), 1);
        assert!(one["files"][0]["diff"].as_str().unwrap().contains("+2"));

        // First commit: compared with the empty tree
        let first = l2["commits"][0]["short"].as_str().unwrap();
        let s = show(&cwd, first, None).unwrap();
        assert!(s["parent"].is_null());
        assert_eq!(s["files"][0]["status"], "A");

        assert!(show(&cwd, "HEAD; rm", None).is_err());
        assert!(show(&cwd, head, Some(&["../x".to_string()])).is_err());
    }

    #[test]
    fn changes_reports_ignored_paths() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(p.join(".gitignore"), "dist/\nfoo/\nbar/*\n!bar/keep.txt\n*.log\n").unwrap();
        std::fs::create_dir_all(p.join("dist/sub")).unwrap();
        std::fs::write(p.join("dist/sub/out.js"), "console.log(1);\n").unwrap();
        std::fs::create_dir_all(p.join("foo")).unwrap();
        std::fs::write(p.join("foo/tracked.txt"), "ok\n").unwrap();
        std::fs::write(p.join("foo/ignored.txt"), "skip\n").unwrap();
        std::fs::create_dir_all(p.join("bar")).unwrap();
        std::fs::write(p.join("bar/keep.txt"), "keep\n").unwrap();
        std::fs::write(p.join("bar/drop.o"), "drop\n").unwrap();
        std::fs::write(p.join("app.log"), "log\n").unwrap();
        std::fs::write(p.join("tracked.log"), "tracked\n").unwrap();
        run(&["add", ".gitignore"]);
        run(&["add", "-f", "foo/tracked.txt", "tracked.log"]);
        run(&["commit", "-qm", "init"]);

        let cwd = p.display().to_string();
        let res = changes_with(&cwd, false, None).unwrap();
        let files = res["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["path"], "bar/keep.txt");
        assert!(res["total"].is_null());

        let ignored: Vec<&str> = res["ignored"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        // Whole ignored dir is reported with trailing '/', without descending into it
        assert!(ignored.contains(&"dist/"), "{ignored:?}");
        assert!(!ignored.iter().any(|x| x.starts_with("dist/sub")), "{ignored:?}");
        // Ignored file matching pattern
        assert!(ignored.contains(&"app.log"), "{ignored:?}");
        // Force-tracked file matching .gitignore is not reported as ignored
        assert!(!ignored.contains(&"tracked.log"), "{ignored:?}");
        // Ignored dir containing a tracked file only marks untracked ignored siblings, not the dir itself
        assert!(!ignored.contains(&"foo/"), "{ignored:?}");
        assert!(ignored.contains(&"foo/ignored.txt"), "{ignored:?}");
        // Negated file is in `files`, while non-negated sibling is in `ignored`
        assert!(ignored.contains(&"bar/drop.o"), "{ignored:?}");
        assert!(!ignored.contains(&"bar/keep.txt"), "{ignored:?}");

        // Single-file diff fetch skips ignored collection
        let one = changes_with(&cwd, true, Some(&["bar/keep.txt".to_string()])).unwrap();
        assert!(one["ignored"].as_array().unwrap().is_empty());
    }

    #[test]
    fn worktrees_lists_main_and_added() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let wt_dir = d.path().join("repo-feat");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        run(&["worktree", "add", "-b", "feat/x", &wt_dir.to_string_lossy()]);

        let from_main = worktrees(&repo.to_string_lossy()).unwrap();
        let list = from_main["worktrees"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["isMain"], true);
        assert_eq!(list[0]["isCurrent"], true);
        assert_eq!(list[0]["branch"], "main");
        assert_eq!(list[1]["isMain"], false);
        assert_eq!(list[1]["isCurrent"], false);
        assert_eq!(list[1]["branch"], "feat/x");

        let from_wt = worktrees(&wt_dir.to_string_lossy()).unwrap();
        let list2 = from_wt["worktrees"].as_array().unwrap();
        assert_eq!(list2[0]["isCurrent"], false);
        assert_eq!(list2[1]["isCurrent"], true);
    }

    #[test]
    fn branches_checkout_push_and_branch_diff() {
        let d = tempfile::tempdir().unwrap();
        let remote = d.path().join("remote.git");
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git(&remote, &["init", "--bare", "-q"]).unwrap().status.success());
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["remote", "add", "origin", &remote.to_string_lossy()]);
        std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        let cwd = repo.to_string_lossy().to_string();

        // Push initial main branch
        let p1 = push(&cwd, None, None, true).unwrap();
        assert_eq!(p1["branch"], "main");
        assert_eq!(p1["remote"], "origin");

        // Create and switch to feature branch
        assert!(checkout(&cwd, "--bad", true, None).is_err());
        let co = checkout(&cwd, "feat/demo", true, None).unwrap();
        assert_eq!(co["branch"], "feat/demo");

        let br = branches(&cwd).unwrap();
        assert_eq!(br["current"], "feat/demo");
        assert_eq!(br["defaultBranch"], "main");
        assert_eq!(br["branches"].as_array().unwrap().len(), 2);

        // Committed change + unstaged edit + untracked file
        std::fs::write(repo.join("base.txt"), "v2\n").unwrap();
        run(&["add", "base.txt"]);
        run(&["commit", "-qm", "update base"]);
        std::fs::write(repo.join("extra.txt"), "hello\nworld\n").unwrap();

        let bd = branch_diff(&cwd, None, false, None).unwrap();
        assert_eq!(bd["base"], "main");
        assert!(bd["mergeBase"].as_str().is_some());
        let files = bd["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        let base_f = files.iter().find(|f| f["path"] == "base.txt").unwrap();
        assert_eq!((base_f["added"].as_u64(), base_f["deleted"].as_u64()), (Some(1), Some(1)));
        let extra_f = files.iter().find(|f| f["path"] == "extra.txt").unwrap();
        assert_eq!(extra_f["status"], "new");
        assert_eq!((extra_f["added"].as_u64(), extra_f["deleted"].as_u64()), (Some(2), Some(0)));

        let one = branch_diff(&cwd, Some("main"), true, Some(&["base.txt".into()])).unwrap();
        assert_eq!(one["files"].as_array().unwrap().len(), 1);
        assert!(one["files"][0]["diff"].as_str().unwrap().contains("+v2"));

        // Push feature branch
        let p2 = push(&cwd, None, None, true).unwrap();
        assert_eq!(p2["branch"], "feat/demo");
        assert!(branch_diff(&cwd, Some("--bad"), false, None).is_err());
    }

    #[test]
    fn checkpoint_capture_diff_and_preserves_real_index() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("a.txt"), "line1\nline2\n").unwrap();
        std::fs::write(repo.join("staged.txt"), "before\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        // Stage a change in the real .git/index so we verify checkpoints never disturb staged changes
        std::fs::write(repo.join("staged.txt"), "staged-v2\n").unwrap();
        run(&["add", "staged.txt"]);

        let cwd = repo.to_string_lossy().to_string();
        let r_base = "refs/yi/checkpoints/s1/t1-base";
        let r_end = "refs/yi/checkpoints/s1/t1-end";
        let t_base = capture_checkpoint(&cwd, r_base).unwrap().unwrap();

        // Simulate an AI turn editing a.txt and creating an untracked nested file
        std::fs::write(repo.join("a.txt"), "line1\nline2-edited\nline3\n").unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/new.txt"), "hello\nworld\n").unwrap();

        let t_end = capture_checkpoint(&cwd, r_end).unwrap().unwrap();
        assert_ne!(t_base, t_end);

        // Real staged index must be untouched
        let cached = git_ok(&repo, &["diff", "--cached", "--name-only"]).unwrap();
        assert_eq!(cached.trim(), "staged.txt");

        // Exact turn diff stats & ref_diff
        let (fc, add, del) = diff_stat_refs(&cwd, r_base, r_end).unwrap();
        assert_eq!((fc, add, del), (2, 4, 1));
        let rd = ref_diff(&cwd, r_base, r_end, true, None).unwrap();
        let files = rd["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        let nf = files.iter().find(|f| f["path"] == "sub/new.txt").unwrap();
        assert_eq!(nf["status"], "new");
        assert!(nf["diff"].as_str().unwrap().contains("+hello"));

        // git.blob reads hidden checkpoint refs cleanly
        let b_old = blob(&cwd, "a.txt", r_base).unwrap();
        let b_new = blob(&cwd, "a.txt", r_end).unwrap();
        assert_eq!(b_old["text"], "line1\nline2\n");
        assert_eq!(b_new["text"], "line1\nline2-edited\nline3\n");
        let b_missing = blob(&cwd, "sub/new.txt", r_base).unwrap();
        assert_eq!(b_missing["exists"], false);

        // Cleanup removes all refs for s1
        delete_session_checkpoints(&cwd, "s1");
        assert!(!git(&repo, &["rev-parse", "--verify", "-q", r_base]).unwrap().status.success());
        assert!(!git(&repo, &["rev-parse", "--verify", "-q", r_end]).unwrap().status.success());
    }

    #[test]
    fn branches_includes_remote_and_excludes_remote_head() {
        let d = tempfile::tempdir().unwrap();
        let remote = d.path().join("remote.git");
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git(&remote, &["init", "--bare", "-q"]).unwrap().status.success());
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["remote", "add", "origin", &remote.to_string_lossy()]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        let cwd = repo.to_string_lossy().to_string();
        push(&cwd, Some("origin"), Some("main"), true).unwrap();
        run(&["checkout", "-qb", "release/1.0"]);
        push(&cwd, Some("origin"), Some("release/1.0"), true).unwrap();
        run(&["remote", "set-head", "origin", "main"]);

        let br = branches(&cwd).unwrap();
        let remotes: Vec<&str> = br["remoteBranches"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(remotes.contains(&"origin/main"), "{remotes:?}");
        assert!(remotes.contains(&"origin/release/1.0"), "{remotes:?}");
        assert!(!remotes.contains(&"origin/HEAD"), "{remotes:?}");

        let local_only = branches_with(&cwd, false).unwrap();
        assert!(local_only["remoteBranches"].as_array().unwrap().is_empty());
        let locals: Vec<&str> = local_only["branches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["name"].as_str())
            .collect();
        assert!(locals.contains(&"main"), "{locals:?}");
        assert!(locals.contains(&"release/1.0"), "{locals:?}");
    }

    #[test]
    fn log_with_searches_subject_author_and_hash() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "alice@example.com"]);
        run(&["config", "user.name", "Alice"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "alpha init"]);
        let first_hash = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        run(&["config", "user.name", "Bob"]);
        std::fs::write(repo.join("a.txt"), "2\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "keepalive pool suffix"]);

        let cwd = repo.to_string_lossy().to_string();
        let by_subj = log_with(&cwd, 0, 20, Some("KEEPALIVE")).unwrap();
        let c1 = by_subj["commits"].as_array().unwrap();
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0]["subject"], "keepalive pool suffix");

        let by_author = log_with(&cwd, 0, 20, Some("alice")).unwrap();
        let c2 = by_author["commits"].as_array().unwrap();
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0]["hash"], first_hash);

        let by_hash = log_with(&cwd, 0, 20, Some(&first_hash[..7])).unwrap();
        let c3 = by_hash["commits"].as_array().unwrap();
        assert_eq!(c3.len(), 1);
        assert_eq!(c3[0]["hash"], first_hash);
    }

    #[test]
    fn review_scope_covers_all_modes_and_safety() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);

        // c1 (root) on main
        std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c1 root"]);
        let c1 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        // Branch feat from main with commits c2, c3, c4
        run(&["checkout", "-qb", "feat"]);
        std::fs::write(repo.join("f1.txt"), "line1\nline2\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c2 add f1"]);
        let c2 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        std::fs::write(repo.join("f2.txt"), "hello\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c3 add f2"]);
        let c3 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        std::fs::write(repo.join("f1.txt"), "line1\nline2\nline3\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c4 edit f1"]);
        let c4 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        // Second non-HEAD branch other
        run(&["checkout", "-qb", "other", "main"]);
        std::fs::write(repo.join("other.txt"), "o1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "other c"]);
        run(&["checkout", "-q", "feat"]);

        // Working tree uncommitted changes: staged edit, unstaged edit, untracked text & binary
        std::fs::write(repo.join("base.txt"), "v1-staged\n").unwrap();
        run(&["add", "base.txt"]);
        std::fs::write(repo.join("f2.txt"), "hello-dirty\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "u1\nu2\n").unwrap();
        std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

        let cwd = repo.to_string_lossy().to_string();

        // 1. Uncommitted: all vs tracked vs staged
        let u_all = review_scope(&cwd, &json!({ "mode": "uncommitted", "uncommittedFilter": "all" })).unwrap();
        assert_eq!(u_all["counts"], json!({ "all": 4, "tracked": 2, "staged": 1 }));
        let af = u_all["files"].as_array().unwrap();
        assert_eq!(af.len(), 4);
        let bin = af.iter().find(|f| f["path"] == "bin.dat").unwrap();
        assert_eq!(bin["binary"], true);
        assert_eq!(bin["untracked"], true);
        assert_eq!(bin["size"].as_u64(), Some(4));

        let u_tracked = review_scope(&cwd, &json!({ "mode": "uncommitted", "uncommittedFilter": "tracked" })).unwrap();
        assert_eq!(u_tracked["files"].as_array().unwrap().len(), 2);

        let u_staged = review_scope(&cwd, &json!({ "mode": "uncommitted", "uncommittedFilter": "staged" })).unwrap();
        let sf = u_staged["files"].as_array().unwrap();
        assert_eq!(sf.len(), 1);
        assert_eq!(sf[0]["path"], "base.txt");
        assert_eq!(sf[0]["staged"], true);

        // 2. Branch compare: pure (exclude uncommitted), includeUncommitted on HEAD, non-HEAD target
        let b_pure = review_scope(&cwd, &json!({ "mode": "branch", "base": "main", "target": "feat", "includeUncommitted": false })).unwrap();
        assert_eq!(b_pure["targetIsHead"], true);
        assert_eq!(b_pure["includeUncommitted"], false);
        assert_eq!(b_pure["baseRev"], c1);
        assert_eq!(b_pure["endRev"], c4);
        assert_eq!(b_pure["commitCount"], 3);
        let bf_pure: Vec<&str> = b_pure["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(bf_pure, vec!["f1.txt", "f2.txt"]);

        let b_dirty = review_scope(&cwd, &json!({ "mode": "branch", "base": "main", "target": "feat", "includeUncommitted": true })).unwrap();
        assert_eq!(b_dirty["includeUncommitted"], true);
        assert!(b_dirty["endRev"].is_null());
        let bf_dirty: Vec<&str> = b_dirty["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(bf_dirty, vec!["base.txt", "bin.dat", "f1.txt", "f2.txt", "untracked.txt"]);

        // Non-HEAD target ignores includeUncommitted
        let b_other = review_scope(&cwd, &json!({ "mode": "branch", "base": "main", "target": "other", "includeUncommitted": true })).unwrap();
        assert_eq!(b_other["targetIsHead"], false);
        assert_eq!(b_other["includeUncommitted"], false);
        let bf_other: Vec<&str> = b_other["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(bf_other, vec!["other.txt"]);

        // 3. Commits: root commit, contiguous chain, non-contiguous, invalid
        let cm_root = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c1] })).unwrap();
        assert_eq!(cm_root["contiguous"], true);
        assert_eq!(cm_root["files"].as_array().unwrap()[0]["path"], "base.txt");

        let cm_contig = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c4, c3] })).unwrap();
        assert_eq!(cm_contig["contiguous"], true);
        assert_eq!(cm_contig["baseRev"], c2);
        assert_eq!(cm_contig["endRev"], c4);
        let cf_contig: Vec<&str> = cm_contig["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(cf_contig, vec!["f1.txt", "f2.txt"]);

        let cm_gap = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c4, c2] })).unwrap();
        assert_eq!(cm_gap["contiguous"], false);
        assert!(cm_gap["baseRev"].is_null());
        let f1 = cm_gap["files"].as_array().unwrap().iter().find(|f| f["path"] == "f1.txt").unwrap();
        assert_eq!(f1["status"], "A");
        assert_eq!(f1["added"], 3);

        let cm_bad = review_scope(&cwd, &json!({ "mode": "commits", "commits": ["deadbeef9999"] })).unwrap();
        assert!(cm_bad["error"].as_str().is_some());

        // 4. Range: A..B, A...B, single ref, diff=true with paths, injection safety
        let r_dot2 = review_scope(&cwd, &json!({ "mode": "range", "range": format!("{c2}..{c4}"), "diff": true, "paths": ["f1.txt"] })).unwrap();
        assert_eq!(r_dot2["baseRev"], c2);
        assert_eq!(r_dot2["endRev"], c4);
        assert_eq!(r_dot2["commitCount"], 2);
        assert_eq!(r_dot2["files"].as_array().unwrap().len(), 1);
        assert!(r_dot2["files"][0]["diff"].as_str().unwrap().contains("+line3"));

        let r_dot3 = review_scope(&cwd, &json!({ "mode": "range", "range": "main...other" })).unwrap();
        assert_eq!(r_dot3["baseRev"], c1);
        assert_eq!(r_dot3["files"].as_array().unwrap()[0]["path"], "other.txt");

        let r_single = review_scope(&cwd, &json!({ "mode": "range", "range": &c3 })).unwrap();
        assert_eq!(r_single["baseRev"], c2);
        assert_eq!(r_single["endRev"], c3);

        let r_bad1 = review_scope(&cwd, &json!({ "mode": "range", "range": "--output=evil" })).unwrap();
        assert!(r_bad1["error"].as_str().is_some());
        let r_bad2 = review_scope(&cwd, &json!({ "mode": "range", "range": "HEAD; rm -rf" })).unwrap();
        assert!(r_bad2["error"].as_str().is_some());
    }

    #[test]
    fn diff_header_parsing_and_capped_line_reads() {
        assert_eq!(parse_diff_git_header("diff --git a/src/x.rs b/src/x.rs\n").as_deref(), Some("src/x.rs"));
        assert_eq!(parse_diff_git_header("diff --git a/with space.txt b/with space.txt\r\n").as_deref(), Some("with space.txt"));
        assert_eq!(parse_diff_git_header("diff --git a/dir/foo b/bar.txt b/dir/foo b/bar.txt\n").as_deref(), Some("dir/foo b/bar.txt"));
        assert_eq!(
            parse_diff_git_header("diff --git \"a/\\344\\270\\255.txt\" \"b/\\344\\270\\255.txt\"\n").as_deref(),
            Some("中.txt")
        );
        assert_eq!(parse_diff_git_header("diff --git \"a/q\\\"t\\tx\" \"b/q\\\"t\\tx\"\n").as_deref(), Some("q\"t\tx"));
        assert_eq!(parse_diff_git_header("diff --git a/one b/two\n"), None);
        assert_eq!(parse_diff_git_header("index 123..456 100644\n"), None);

        let data = b"short\nthis line is far too long\nok\nunterminated";
        let mut r = std::io::BufReader::with_capacity(4, &data[..]);
        let mut buf = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), (6, false));
        assert_eq!(buf, b"short\n");
        let (n, truncated) = read_line_capped(&mut r, &mut buf, 10).unwrap();
        assert!(truncated && n == 26 && buf.is_empty());
        assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), (3, false));
        assert_eq!(buf, b"ok\n");
        assert_eq!(read_line_capped(&mut r, &mut buf, 20).unwrap(), (12, false));
        assert_eq!(buf, b"unterminated");
        assert_eq!(read_line_capped(&mut r, &mut buf, 20).unwrap().0, 0);
    }

    #[test]
    fn review_scope_batched_diff_handles_special_paths_and_oversized_files() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("dir/foo b")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        let names = ["plain.txt", "with space.txt", "dir/foo b/bar.txt", "中文.txt", "big.txt"];
        for n in names {
            std::fs::write(repo.join(n), "orig\n").unwrap();
        }
        std::fs::write(repo.join("bin.dat"), [0u8, 1, 2]).unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c1"]);
        let c1 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        for (i, n) in names.iter().enumerate() {
            if *n != "big.txt" {
                std::fs::write(repo.join(n), format!("orig\nadded_{i}\n")).unwrap();
            }
        }
        // Over DIFF_MAX of diff text but few enough lines to go through the streaming batch.
        let big: String = (0..3000).map(|i| format!("{i:04} {}\n", "x".repeat(95))).collect();
        assert!(big.len() > DIFF_MAX);
        std::fs::write(repo.join("big.txt"), &big).unwrap();
        std::fs::write(repo.join("bin.dat"), [0u8, 9, 9, 9]).unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c2"]);
        let c2 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        std::fs::write(repo.join("plain.txt"), "orig\nadded_0\nc3_line\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "c3"]);
        let c3 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        let cwd = repo.to_string_lossy().to_string();
        let find = |res: &Value, p: &str| res["files"].as_array().unwrap().iter().find(|f| f["path"] == p).cloned();

        // Range between two revisions: every file comes out of one batched `git diff`.
        let rng = review_scope(&cwd, &json!({ "mode": "range", "range": format!("{c1}..{c2}"), "diff": true })).unwrap();
        assert_eq!(rng["files"].as_array().unwrap().len(), 6, "{rng}");
        for (i, n) in names.iter().enumerate() {
            let f = find(&rng, n).unwrap_or_else(|| panic!("missing {n}: {rng}"));
            let diff = f["diff"].as_str().unwrap();
            if *n == "big.txt" {
                assert!(diff.is_empty(), "oversized diff must be omitted");
                assert_eq!(f["added"], 3000);
            } else {
                assert!(diff.contains(&format!("+added_{i}")), "{n}: {diff}");
                assert!(!diff.contains("+0001 "), "{n} must not swallow big.txt: {diff}");
            }
        }
        assert_eq!(find(&rng, "bin.dat").unwrap()["binary"], true);

        // A `paths` filter pushes down to git and only returns the requested files.
        let sel = review_scope(
            &cwd,
            &json!({ "mode": "range", "range": format!("{c1}..{c2}"), "diff": true, "paths": ["中文.txt", "dir/foo b/bar.txt"] }),
        )
        .unwrap();
        let mut sel_paths: Vec<&str> = sel["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        sel_paths.sort();
        assert_eq!(sel_paths, vec!["dir/foo b/bar.txt", "中文.txt"]);
        assert!(find(&sel, "中文.txt").unwrap()["diff"].as_str().unwrap().contains("+added_3"));
        let empty = review_scope(&cwd, &json!({ "mode": "range", "range": format!("{c1}..{c2}"), "diff": true, "paths": [] })).unwrap();
        assert!(empty["files"].as_array().unwrap().is_empty());

        // Non-contiguous commits with diffs.
        let gap = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c3, c1], "diff": true })).unwrap();
        assert_eq!(gap["contiguous"], false);
        let plain = find(&gap, "plain.txt").unwrap();
        assert!(plain["diff"].as_str().unwrap().contains("+c3_line"), "{gap}");

        // Uncommitted: tracked edits batched, untracked read once, `paths` filter respected.
        std::fs::write(repo.join("with space.txt"), "orig\nadded_1\ndirty\n").unwrap();
        std::fs::write(repo.join("dir/foo b/bar.txt"), "orig\nadded_2\ndirty2\n").unwrap();
        std::fs::write(repo.join("new file.txt"), "n1\nn2\n").unwrap();
        let unc = review_scope(&cwd, &json!({ "mode": "uncommitted", "diff": true })).unwrap();
        assert_eq!(unc["files"].as_array().unwrap().len(), 3, "{unc}");
        assert!(find(&unc, "with space.txt").unwrap()["diff"].as_str().unwrap().contains("+dirty"));
        assert!(find(&unc, "dir/foo b/bar.txt").unwrap()["diff"].as_str().unwrap().contains("+dirty2"));
        let nf = find(&unc, "new file.txt").unwrap();
        assert_eq!(nf["added"], 2);
        assert!(nf["diff"].as_str().unwrap().contains("+n2"));

        let unc_sel = review_scope(&cwd, &json!({ "mode": "uncommitted", "diff": true, "paths": ["new file.txt", "with space.txt"] })).unwrap();
        let mut us: Vec<&str> = unc_sel["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        us.sort();
        assert_eq!(us, vec!["new file.txt", "with space.txt"]);
        let unc_empty = review_scope(&cwd, &json!({ "mode": "uncommitted", "diff": true, "paths": [] })).unwrap();
        assert!(unc_empty["files"].as_array().unwrap().is_empty());

        // Branch compare including uncommitted changes.
        run(&["checkout", "-qb", "feat", &c2]);
        std::fs::write(repo.join("plain.txt"), "orig\nadded_0\nfeat_line\n").unwrap();
        run(&["commit", "-qam", "feat"]);
        std::fs::write(repo.join("with space.txt"), "orig\nadded_1\nfeat_dirty\n").unwrap();
        let br = review_scope(&cwd, &json!({ "mode": "branch", "base": c2, "target": "feat", "includeUncommitted": true, "diff": true })).unwrap();
        assert!(find(&br, "plain.txt").unwrap()["diff"].as_str().unwrap().contains("+feat_line"), "{br}");
        assert!(find(&br, "with space.txt").unwrap()["diff"].as_str().unwrap().contains("+feat_dirty"), "{br}");
        assert!(find(&br, "new file.txt").unwrap()["diff"].as_str().unwrap().contains("+n1"), "{br}");
    }

    #[test]
    fn branch_lifecycle_fetch_pull_merge_rebase_and_worktree_prune() {
        let d = tempfile::tempdir().unwrap();
        let remote_bare = d.path().join("remote.git");
        let repo = d.path().join("repo");
        let wt_root = d.path().join("wt-root");
        std::fs::create_dir_all(&remote_bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();

        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{dir:?} {a:?}");
        run(&remote_bare, &["init", "--bare", "-q", "-b", "main"]);

        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        run(&repo, &["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);
        run(&repo, &["remote", "add", "origin", &remote_bare.to_string_lossy()]);
        run(&repo, &["push", "-u", "origin", "main"]);

        // Create a second clone to push an upstream commit onto origin/main
        let clone2 = d.path().join("clone2");
        run(d.path(), &["clone", "-q", &remote_bare.to_string_lossy(), &clone2.to_string_lossy()]);
        run(&clone2, &["config", "user.email", "t2@t"]);
        run(&clone2, &["config", "user.name", "t2"]);
        std::fs::write(clone2.join("remote.txt"), "from remote\n").unwrap();
        run(&clone2, &["add", "."]);
        run(&clone2, &["commit", "-qm", "remote commit"]);
        run(&clone2, &["push", "-q", "origin", "main"]);

        let cwd = repo.to_string_lossy().to_string();

        // 1. fetch & pull
        fetch(&cwd, None, true).unwrap();
        let wt_before_pull = worktrees_with(&cwd, true).unwrap();
        assert_eq!(wt_before_pull["defaultBranch"], "main");
        assert_eq!(wt_before_pull["worktrees"][0]["behind"].as_u64(), Some(1));
        pull(&cwd, false).unwrap();
        assert!(repo.join("remote.txt").exists());

        // 2. worktree_add_with (new branch + existing branch), details, merge back to main, prune
        let added1 = worktree_add_with(&wt_root, &cwd, "feat-a", Some("feat/a"), Some("main"), false, false).unwrap();
        let wt_a = added1["path"].as_str().unwrap().to_string();
        std::fs::write(Path::new(&wt_a).join("a.txt"), "feature a\n").unwrap();
        run(Path::new(&wt_a), &["add", "."]);
        run(Path::new(&wt_a), &["commit", "-qm", "feat a"]);

        let added2 = worktree_add_with(&wt_root, &cwd, "feat-dirty", Some("feat/dirty"), Some("main"), false, false).unwrap();
        let wt_dirty = added2["path"].as_str().unwrap().to_string();
        std::fs::write(Path::new(&wt_dirty).join("dirty.txt"), "wip\n").unwrap();

        let det = worktrees_with(&cwd, true).unwrap();
        let list = det["worktrees"].as_array().unwrap();
        let info_a = list.iter().find(|w| w["branch"] == "feat/a").unwrap();
        assert_eq!(info_a["dirtyCount"], 0);
        assert_eq!(info_a["merged"], false);
        assert_eq!(info_a["aheadBase"], 1);
        let info_dirty = list.iter().find(|w| w["branch"] == "feat/dirty").unwrap();
        assert_eq!(info_dirty["dirtyCount"], 1);

        // Merge feat/a back into main while calling from inside wt_a!
        merge(&wt_a, "feat/a", Some("main"), false, None).unwrap();
        assert!(repo.join("a.txt").exists());
        let det_after = worktrees_with(&cwd, true).unwrap();
        let info_a2 = det_after["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["branch"] == "feat/a")
            .unwrap();
        assert_eq!(info_a2["merged"], true);

        // worktree_prune should remove clean merged wt_a and skip dirty wt_dirty
        let pruned = worktree_prune(&cwd, None, true).unwrap();
        assert_eq!(pruned["removed"].as_array().unwrap().len(), 1);
        assert!(!Path::new(&wt_a).exists());
        assert!(Path::new(&wt_dirty).exists());
        assert!(git_ok(&repo, &["branch", "--list", "feat/a"]).unwrap().trim().is_empty());

        // Cannot remove main; can remove dirty worktree with force
        assert!(worktree_remove_in_repo(&cwd, &cwd, true, false).is_err());
        worktree_remove_in_repo(&cwd, &wt_dirty, true, true).unwrap();
        assert!(!Path::new(&wt_dirty).exists());

        // 3. Rebase, squash merge, conflict abort, branch rename & delete
        checkout(&cwd, "feat/squash", true, Some("main")).unwrap();
        std::fs::write(repo.join("sq.txt"), "s1\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "sq 1"]);
        std::fs::write(repo.join("sq.txt"), "s2\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "sq 2"]);

        // Advance main while feat/squash is branched off earlier commit
        checkout(&cwd, "main", false, None).unwrap();
        std::fs::write(repo.join("main2.txt"), "m2\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "main advance"]);

        // Rebase feat/squash onto main
        checkout(&cwd, "feat/squash", false, None).unwrap();
        rebase(&cwd, "main").unwrap();
        assert!(repo.join("main2.txt").exists());

        // Squash merge feat/squash back into main
        merge(&cwd, "feat/squash", Some("main"), true, Some("feat: squashed")).unwrap();
        checkout(&cwd, "main", false, None).unwrap();
        assert!(repo.join("sq.txt").exists());
        assert_eq!(std::fs::read_to_string(repo.join("sq.txt")).unwrap(), "s2\n");

        // Conflict test for merge + squash merge + rebase (must abort cleanly)
        checkout(&cwd, "conflict-b", true, Some("main")).unwrap();
        std::fs::write(repo.join("base.txt"), "branch-b\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "edit base on b"]);
        checkout(&cwd, "main", false, None).unwrap();
        std::fs::write(repo.join("base.txt"), "main-edit\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "edit base on main"]);

        assert!(merge(&cwd, "conflict-b", None, false, None).is_err());
        assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());
        assert!(merge(&cwd, "conflict-b", None, true, None).is_err());
        assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());

        checkout(&cwd, "conflict-b", false, None).unwrap();
        assert!(rebase(&cwd, "main").is_err());
        assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());

        // Open existing branch in worktree & verify branch_delete refuses occupied branch
        checkout(&cwd, "main", false, None).unwrap();
        let existing_wt = worktree_add_with(&wt_root, &cwd, "cb-wt", Some("conflict-b"), None, true, false).unwrap();
        let cb_path = existing_wt["path"].as_str().unwrap().to_string();
        assert!(branch_delete(&cwd, "conflict-b", true).is_err());
        worktree_remove_in_repo(&cwd, &cb_path, false, false).unwrap();

        // Rename & delete (-d fails on unmerged, -D succeeds)
        let renamed = rename_branch(&cwd, Some("conflict-b"), "conflict-renamed", false).unwrap();
        assert_eq!(renamed["oldBranch"], "conflict-b");
        assert_eq!(renamed["branch"], "conflict-renamed");
        assert!(branch_delete(&cwd, "conflict-renamed", false).is_err());
        branch_delete(&cwd, "conflict-renamed", true).unwrap();

        // Clean checkout of remote tracking branch
        checkout(&cwd, "origin/main", false, None).unwrap();
    }

    #[test]
    fn worktree_env_skips_unignored_env_on_target_branch_and_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "legacy"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("README.md"), "legacy\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "legacy"]);

        run(&repo, &["checkout", "-qb", "main"]);
        std::fs::write(repo.join(".gitignore"), ".env*\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "ignore env"]);

        std::fs::write(repo.join(".env.local"), "SECRET=123\n").unwrap();
        let wt_root = d.path().join("wt");
        let main_cwd = repo.to_string_lossy().to_string();
        // Target branch `legacy` does not ignore .env.local, so prepare_worktree_env must skip it.
        let (wt_path, _) = worktree_add_session(&wt_root, &main_cwd, "leg", None, None, Some("legacy"), false).unwrap();
        assert!(!Path::new(&wt_path).join(".env.local").exists());
        assert!(git_ok(Path::new(&wt_path), &["status", "--porcelain"]).unwrap().trim().is_empty());

        #[cfg(unix)]
        {
            let outside = d.path().join("outside-target");
            std::fs::create_dir_all(&outside).unwrap();
            let sub_wt = wt_root.join("sym-wt");
            std::fs::create_dir_all(&sub_wt).unwrap();
            std::os::unix::fs::symlink(&outside, sub_wt.join("sub")).unwrap();
            std::os::unix::fs::symlink(outside.join("leak.env"), sub_wt.join(".env.local")).unwrap();
            let sub_canon = sub_wt.canonicalize().unwrap();
            assert!(safe_worktree_dest(&sub_wt, &sub_canon, "sub/.env.local").is_none());
            assert!(safe_worktree_dest(&sub_wt, &sub_canon, ".env.local").is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn untracked_diff_does_not_follow_symlinks_outside_repo() {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside-secret.txt");
        std::fs::write(&outside, "TOP_SECRET_VALUE\n").unwrap();

        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);

        std::os::unix::fs::symlink(&outside, repo.join("leak.txt")).unwrap();
        let cwd = repo.to_string_lossy().to_string();

        let ch = changes_with(&cwd, true, None).unwrap();
        let leak_ch = ch["files"].as_array().unwrap().iter().find(|f| f["path"] == "leak.txt").unwrap();
        let ch_diff = leak_ch["diff"].as_str().unwrap();
        assert!(!ch_diff.contains("TOP_SECRET_VALUE"), "{ch_diff}");
        assert!(ch_diff.contains("outside-secret.txt"), "{ch_diff}");

        let bd = branch_diff(&cwd, Some("main"), true, None).unwrap();
        let leak_bd = bd["files"].as_array().unwrap().iter().find(|f| f["path"] == "leak.txt").unwrap();
        assert!(!leak_bd["diff"].as_str().unwrap().contains("TOP_SECRET_VALUE"));

        let rs = review_scope(&cwd, &json!({"mode": "uncommitted", "diff": true})).unwrap();
        let leak_rs = rs["files"].as_array().unwrap().iter().find(|f| f["path"] == "leak.txt").unwrap();
        assert!(!leak_rs["diff"].as_str().unwrap().contains("TOP_SECRET_VALUE"));
        assert!(leak_rs["diff"].as_str().unwrap().contains("outside-secret.txt"));
    }

    #[test]
    fn staged_rename_preserves_old_path_and_commits_and_discards_cleanly() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("old.txt"), "line1\nline2\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);

        run(&repo, &["mv", "old.txt", "new.txt"]);
        let cwd = repo.to_string_lossy().to_string();

        let ch = changes_with(&cwd, true, None).unwrap();
        let item = ch["files"].as_array().unwrap().iter().find(|f| f["path"] == "new.txt").unwrap();
        assert_eq!(item["oldPath"], "old.txt");
        assert!(item["diff"].as_str().unwrap().contains("rename from old.txt"), "{}", item["diff"]);

        let rs = review_scope(&cwd, &json!({"mode": "uncommitted", "diff": true})).unwrap();
        let ritem = rs["files"].as_array().unwrap().iter().find(|f| f["path"] == "new.txt").unwrap();
        assert_eq!(ritem["oldPath"], "old.txt");

        // Discard with both new and old paths restores working tree cleanly
        discard(&cwd, &["new.txt".into(), "old.txt".into()]).unwrap();
        assert!(repo.join("old.txt").exists() && !repo.join("new.txt").exists());
        assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());

        // Rename again with another unrelated staged change and commit only the rename pair
        std::fs::write(repo.join("other.txt"), "stay-staged\n").unwrap();
        run(&repo, &["add", "other.txt"]);
        run(&repo, &["mv", "old.txt", "new.txt"]);
        commit(&cwd, &["new.txt".into(), "old.txt".into()], "rename old to new").unwrap();
        let remain = git_ok(&repo, &["status", "--porcelain"]).unwrap();
        assert_eq!(remain.trim(), "A  other.txt");
        assert!(!repo.join("old.txt").exists() && repo.join("new.txt").exists());
    }

    #[test]
    fn discard_batch_and_prune_empty_dirs() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("keep_dir")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("mod.txt"), "v1\n").unwrap();
        std::fs::write(repo.join("staged_mod.txt"), "s1\n").unwrap();
        std::fs::write(repo.join("staged_del.txt"), "bye\n").unwrap();
        std::fs::write(repo.join("old_ren.txt"), "ren\n").unwrap();
        std::fs::write(repo.join("keep_dir/tracked.txt"), "stay\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        // Create every kind of uncommitted change
        std::fs::write(repo.join("mod.txt"), "v2\n").unwrap();
        std::fs::write(repo.join("staged_mod.txt"), "s2\n").unwrap();
        run(&["add", "staged_mod.txt"]);
        run(&["rm", "-q", "staged_del.txt"]);
        run(&["mv", "old_ren.txt", "new_ren.txt"]);
        std::fs::write(repo.join("staged_new_edited.txt"), "index\n").unwrap();
        run(&["add", "staged_new_edited.txt"]);
        std::fs::write(repo.join("staged_new_edited.txt"), "worktree\n").unwrap();

        std::fs::create_dir_all(repo.join(".tmp-shots/sub")).unwrap();
        std::fs::write(repo.join(".tmp-shots/sub/a.png"), "a").unwrap();
        std::fs::write(repo.join(".tmp-shots/sub/b.png"), "b").unwrap();

        std::fs::create_dir_all(repo.join("partial")).unwrap();
        std::fs::write(repo.join("partial/keep.txt"), "keep").unwrap();
        std::fs::write(repo.join("partial/drop.txt"), "drop").unwrap();

        std::fs::write(repo.join("keep_dir/untracked.txt"), "u").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        assert!(discard(&cwd, &[".git/config".into()]).is_err());
        assert!(discard(&cwd, &["../escape".into()]).is_err());

        discard(
            &cwd,
            &[
                "mod.txt".into(),
                "staged_mod.txt".into(),
                "staged_del.txt".into(),
                "new_ren.txt".into(),
                "old_ren.txt".into(),
                "staged_new_edited.txt".into(),
                ".tmp-shots/sub/a.png".into(),
                ".tmp-shots/sub/b.png".into(),
                "partial/drop.txt".into(),
                "keep_dir/untracked.txt".into(),
            ],
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(repo.join("mod.txt")).unwrap(), "v1\n");
        assert_eq!(std::fs::read_to_string(repo.join("staged_mod.txt")).unwrap(), "s1\n");
        assert_eq!(std::fs::read_to_string(repo.join("staged_del.txt")).unwrap(), "bye\n");
        assert_eq!(std::fs::read_to_string(repo.join("old_ren.txt")).unwrap(), "ren\n");
        assert!(!repo.join("new_ren.txt").exists());
        assert!(!repo.join("staged_new_edited.txt").exists());
        assert!(!repo.join(".tmp-shots/sub").exists());
        assert!(!repo.join(".tmp-shots").exists());
        assert!(repo.join("partial/keep.txt").exists() && !repo.join("partial/drop.txt").exists());
        assert!(repo.join("keep_dir/tracked.txt").exists() && !repo.join("keep_dir/untracked.txt").exists());
        assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "?? partial/");
    }

    #[test]
    fn discard_unborn_head() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("nested/dir")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("nested/dir/staged.txt"), "staged\n").unwrap();
        run(&["add", "nested/dir/staged.txt"]);
        std::fs::write(repo.join("nested/dir/untracked.txt"), "untracked\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        discard(&cwd, &["nested/dir/staged.txt".into(), "nested/dir/untracked.txt".into()]).unwrap();
        assert!(!repo.join("nested").exists());
        assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());
    }

    #[test]
    fn only_pathspec_filters_changes_branch_ref_and_show() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("src/a.txt"), "a1\n").unwrap();
        std::fs::write(repo.join("src/b.txt"), "b1\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);

        run(&repo, &["checkout", "-qb", "feat"]);
        std::fs::write(repo.join("src/a.txt"), "a1\na2\n").unwrap();
        std::fs::write(repo.join("src/b.txt"), "b1\nb2\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "feat changes"]);
        let hash = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        std::fs::write(repo.join("src/a.txt"), "a1\na2\na3\n").unwrap();
        std::fs::write(repo.join("src/b.txt"), "b1\nb2\nb3\n").unwrap();
        std::fs::write(repo.join("src/new.txt"), "hello\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        assert_eq!(detect_default_branch(&repo).as_deref(), Some("main"));

        let ch_empty = changes_with(&cwd, true, Some(&[])).unwrap();
        assert_eq!(ch_empty["files"].as_array().unwrap().len(), 0);

        let ch_one = changes_with(&cwd, true, Some(&["src/new.txt".into()])).unwrap();
        let ch_files = ch_one["files"].as_array().unwrap();
        assert_eq!(ch_files.len(), 1);
        assert_eq!(ch_files[0]["path"], "src/new.txt");
        assert!(ch_files[0]["diff"].as_str().unwrap().contains("+hello"));

        let bd_one = branch_diff(&cwd, Some("main"), true, Some(&["src/a.txt".into()])).unwrap();
        let bd_files = bd_one["files"].as_array().unwrap();
        assert_eq!(bd_files.len(), 1);
        assert_eq!(bd_files[0]["path"], "src/a.txt");
        assert!(bd_files[0]["diff"].as_str().unwrap().contains("+a3"));

        let bd_empty = branch_diff(&cwd, Some("main"), true, Some(&[])).unwrap();
        assert!(bd_empty["files"].as_array().unwrap().is_empty());

        let sh_one = show(&cwd, &hash, Some(&["src/b.txt".into()])).unwrap();
        let sh_files = sh_one["files"].as_array().unwrap();
        assert_eq!(sh_files.len(), 1);
        assert_eq!(sh_files[0]["path"], "src/b.txt");
        assert!(sh_files[0]["diff"].as_str().unwrap().contains("+b2"));

        let sh_empty = show(&cwd, &hash, Some(&[])).unwrap();
        assert!(sh_empty["files"].as_array().unwrap().is_empty());
    }

    #[test]
    fn leading_dash_and_glob_like_filenames_work_across_git_ops() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("dir")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("-draft.txt"), "v1\n").unwrap();
        std::fs::write(repo.join("dir/[id].txt"), "glob-like v1\n").unwrap();
        std::fs::write(repo.join("dir/i.txt"), "sibling v1\n").unwrap();
        let lit_dash = literal_pathspec("-draft.txt");
        let lit_bracket = literal_pathspec("dir/[id].txt");
        run(&["add", "--", &lit_dash, &lit_bracket, "dir/i.txt"]);
        run(&["commit", "-qm", "init special filenames"]);

        run(&["checkout", "-qb", "feat"]);
        std::fs::write(repo.join("-draft.txt"), "v2\n").unwrap();
        std::fs::write(repo.join("dir/[id].txt"), "glob-like v2\n").unwrap();
        run(&["add", "--", &lit_dash, &lit_bracket]);
        run(&["commit", "-qm", "feat update"]);
        let hash = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

        std::fs::write(repo.join("-draft.txt"), "v3\n").unwrap();
        std::fs::write(repo.join("-new.txt"), "new dash\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        assert!(check_paths(&["".into()]).is_err());
        assert!(check_paths(&["/etc/passwd".into()]).is_err());
        assert!(check_paths(&["\\abs".into()]).is_err());
        assert!(check_paths(&["../escape".into()]).is_err());
        assert!(check_paths(&["a/../b".into()]).is_err());

        let ch_dash = changes_with(&cwd, true, Some(&["-draft.txt".into()])).unwrap();
        let ch_dash_files = ch_dash["files"].as_array().unwrap();
        assert_eq!(ch_dash_files.len(), 1);
        assert_eq!(ch_dash_files[0]["path"], "-draft.txt");
        assert!(ch_dash_files[0]["diff"].as_str().unwrap().contains("+v3"));

        let ch_new = changes_with(&cwd, true, Some(&["-new.txt".into()])).unwrap();
        assert_eq!(ch_new["files"][0]["path"], "-new.txt");
        assert!(ch_new["files"][0]["diff"].as_str().unwrap().contains("+new dash"));

        let b = blob(&cwd, "-draft.txt", "HEAD").unwrap();
        assert_eq!(b["text"], "v2\n");

        let sh = show(&cwd, &hash, Some(&["-draft.txt".into(), "dir/[id].txt".into()])).unwrap();
        let sh_paths: Vec<&str> = sh["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_eq!(sh_paths, vec!["-draft.txt", "dir/[id].txt"]);

        let bd = branch_diff(&cwd, Some("main"), true, Some(&["-draft.txt".into()])).unwrap();
        assert_eq!(bd["files"].as_array().unwrap().len(), 1);
        assert!(bd["files"][0]["diff"].as_str().unwrap().contains("+v3"));

        commit(&cwd, &["-new.txt".into()], "commit dash file").unwrap();
        assert_eq!(blob(&cwd, "-new.txt", "HEAD").unwrap()["text"], "new dash\n");

        discard(&cwd, &["-draft.txt".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("-draft.txt")).unwrap(), "v2\n");

        // Bracket-like filenames must remain literal without matching sibling files like `dir/i.txt`
        std::fs::write(repo.join("dir/[id].txt"), "glob-like v3\n").unwrap();
        std::fs::write(repo.join("dir/i.txt"), "sibling modified\n").unwrap();

        let ch_br = changes_with(&cwd, true, Some(&["dir/[id].txt".into()])).unwrap();
        let ch_br_files = ch_br["files"].as_array().unwrap();
        assert_eq!(ch_br_files.len(), 1);
        assert_eq!(ch_br_files[0]["path"], "dir/[id].txt");
        assert!(ch_br_files[0]["diff"].as_str().unwrap().contains("+glob-like v3"));

        commit(&cwd, &["dir/[id].txt".into()], "commit literal bracket").unwrap();
        assert_eq!(blob(&cwd, "dir/[id].txt", "HEAD").unwrap()["text"], "glob-like v3\n");
        assert_eq!(std::fs::read_to_string(repo.join("dir/i.txt")).unwrap(), "sibling modified\n");
        assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "M dir/i.txt");

        std::fs::write(repo.join("dir/[id].txt"), "glob-like v4\n").unwrap();
        discard(&cwd, &["dir/[id].txt".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("dir/[id].txt")).unwrap(), "glob-like v3\n");
        assert_eq!(std::fs::read_to_string(repo.join("dir/i.txt")).unwrap(), "sibling modified\n");
    }

    #[test]
    fn hooks_do_not_inherit_git_literal_pathspecs() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let hooks_dir = d.path().join("hooks");
        let wt_root = d.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&hooks_dir).unwrap();

        let write_hook = |name: &str, body: &str| {
            let p = hooks_dir.join(name);
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
        };

        write_hook(
            "pre-commit",
            "#!/bin/sh\nif [ -n \"${GIT_LITERAL_PATHSPECS:-}\" ] || [ -n \"${GIT_ICASE_PATHSPECS:-}\" ]; then\n  echo \"pathspec env leaked: literal=${GIT_LITERAL_PATHSPECS:-} icase=${GIT_ICASE_PATHSPECS:-}\" >&2\n  exit 1\nfi\ngit_dir=\"$(git rev-parse --git-dir)\" || exit 1\nmatched=\"$(git diff --cached --name-only -- '*.ts')\" || exit 1\nprintf '%s\\n' \"$matched\" > \"$git_dir/pre-commit-matched.txt\"\ntest -n \"$matched\"\n",
        );
        write_hook(
            "post-checkout",
            "#!/bin/sh\nif [ -n \"${GIT_LITERAL_PATHSPECS:-}\" ] || [ -n \"${GIT_ICASE_PATHSPECS:-}\" ]; then\n  echo \"pathspec env leaked: literal=${GIT_LITERAL_PATHSPECS:-} icase=${GIT_ICASE_PATHSPECS:-}\" >&2\n  exit 1\nfi\ngit_dir=\"$(git rev-parse --git-dir)\" || exit 1\nprintf '%s:%s' \"${GIT_LITERAL_PATHSPECS:-}\" \"${GIT_ICASE_PATHSPECS:-}\" > \"$git_dir/post-checkout-env.txt\"\ngit ls-files -- '*.ts' > \"$git_dir/post-checkout-matched.txt\"\n",
        );

        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("README.md"), "init\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-qm", "init"]);

        let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
        run(&["config", "core.hooksPath", &hooks_fwd]);

        std::fs::write(repo.join("[id].ts"), "export const id = 1;\n").unwrap();
        std::fs::write(repo.join("i.ts"), "export const i = 2;\n").unwrap();
        let cwd = repo.to_string_lossy().to_string();

        commit(&cwd, &["[id].ts".into()], "commit with pre-commit hook").unwrap();
        let pre_matched = std::fs::read_to_string(repo.join(".git/pre-commit-matched.txt")).unwrap();
        assert_eq!(pre_matched.lines().collect::<Vec<_>>(), vec!["[id].ts"]);
        assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "?? i.ts");

        checkout(&cwd, "feat", true, None).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join(".git/post-checkout-env.txt")).unwrap(), ":");
        let co_matched = std::fs::read_to_string(repo.join(".git/post-checkout-matched.txt")).unwrap();
        assert!(co_matched.lines().any(|l| l == "[id].ts"), "co_matched={co_matched:?}");

        let wt = worktree_add(&wt_root, &cwd, "wt1", None, None).unwrap();
        let wt_path = wt["path"].as_str().unwrap();
        let wt_git_raw = git_ok(Path::new(wt_path), &["rev-parse", "--git-dir"]).unwrap();
        let wt_git_p = Path::new(wt_git_raw.trim());
        let wt_git_dir = if wt_git_p.is_absolute() {
            wt_git_p.to_path_buf()
        } else {
            Path::new(wt_path).join(wt_git_p)
        };
        assert_eq!(std::fs::read_to_string(wt_git_dir.join("post-checkout-env.txt")).unwrap(), ":");
        let wt_matched = std::fs::read_to_string(wt_git_dir.join("post-checkout-matched.txt")).unwrap();
        assert!(wt_matched.lines().any(|l| l == "[id].ts"), "wt_matched={wt_matched:?}");
    }

    #[test]
    fn git_cmd_clears_pathspec_env_vars_and_isolates_case_differing_files() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let cmd = git_cmd(&repo, &["commit", "-m", "x", "--", ":(literal)Foo.ts"]);
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        for key in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
        ] {
            assert_eq!(
                envs.get(std::ffi::OsStr::new(key)),
                Some(&None),
                "{key} should be cleared on git child processes"
            );
        }

        // Case-insensitive filesystems cannot hold both `Foo.ts` and `foo.ts` simultaneously.
        std::fs::write(repo.join("Foo.ts"), "upper v1\n").unwrap();
        if repo.join("foo.ts").exists() {
            return;
        }

        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("foo.ts"), "lower v1\n").unwrap();
        run(&["add", "--", ":(literal)Foo.ts", ":(literal)foo.ts"]);
        run(&["commit", "-qm", "init"]);

        std::fs::write(repo.join("Foo.ts"), "upper v2\n").unwrap();
        std::fs::write(repo.join("foo.ts"), "lower v2\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        commit(&cwd, &["Foo.ts".into()], "commit upper only").unwrap();
        assert_eq!(blob(&cwd, "Foo.ts", "HEAD").unwrap()["text"], "upper v2\n");
        assert_eq!(blob(&cwd, "foo.ts", "HEAD").unwrap()["text"], "lower v1\n");
        assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "M foo.ts");

        std::fs::write(repo.join("Foo.ts"), "upper v3\n").unwrap();
        discard(&cwd, &["Foo.ts".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("Foo.ts")).unwrap(), "upper v2\n");
        assert_eq!(std::fs::read_to_string(repo.join("foo.ts")).unwrap(), "lower v2\n");
    }

    #[test]
    fn commit_detects_same_size_racy_git_edits_across_temp_index() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "core.trustctime", "false"]);

        let past_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_sub(5);
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(past_secs);
        let set_mtime = |p: &Path, t: std::time::SystemTime| {
            std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        };

        let a = repo.join("a.txt");
        let b = repo.join("b.txt");
        std::fs::write(&a, "alpha v1\n").unwrap();
        std::fs::write(&b, "bravo v1\n").unwrap();
        set_mtime(&a, past);
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        // Pin `.git/index` mtime to `past` alongside `a.txt` (`ce.mtime == index.mtime`),
        // then write same-length v2 contents backdated to `past`.
        set_mtime(&repo.join(".git/index"), past);
        std::fs::write(&a, "alpha v2\n").unwrap();
        set_mtime(&a, past);
        std::fs::write(&b, "bravo v2\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        commit(&cwd, &["a.txt".into()], "commit racy a").unwrap();
        assert_eq!(blob(&cwd, "a.txt", "HEAD").unwrap()["text"], "alpha v2\n");
        assert_eq!(blob(&cwd, "b.txt", "HEAD").unwrap()["text"], "bravo v1\n");
        assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "M b.txt");
    }

    #[test]
    fn commit_handles_large_batches_and_validates_fallback_cmdline_limit() {
        assert_eq!(parse_git_version("git version 2.25.1"), Some((2, 25)));
        assert_eq!(parse_git_version("git version 2.26.0"), Some((2, 26)));
        assert_eq!(parse_git_version("git version 2.39.5"), Some((2, 39)));
        assert_eq!(parse_git_version("git version 2.54.0.windows.1"), Some((2, 54)));
        assert_eq!(parse_git_version("git version 2.39.3 (Apple Git-146)"), Some((2, 39)));
        assert_eq!(parse_git_version("not-a-version"), None);

        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("batch")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("staged-del.txt"), "del\n").unwrap();
        std::fs::write(repo.join("untouched.txt"), "keep v1\n").unwrap();
        std::fs::write(repo.join("small.txt"), "small v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        std::fs::write(repo.join("untouched.txt"), "keep v2\n").unwrap();
        std::fs::write(repo.join("small.txt"), "small v2\n").unwrap();
        run(&["rm", "-q", "staged-del.txt"]);

        let pad = "a".repeat(80);
        let mut batch_paths: Vec<String> = Vec::with_capacity(360);
        for i in 0..360 {
            let rel = format!("batch/file_{i:04}_{pad}.txt");
            std::fs::write(repo.join(&rel), format!("{i}\n")).unwrap();
            batch_paths.push(rel);
        }

        let lit_batch: Vec<String> = batch_paths.iter().map(|p| literal_pathspec(p)).collect();
        let mut oversized_args = vec!["commit", "-m", "too long", "--"];
        oversized_args.extend(lit_batch.iter().map(String::as_str));
        assert!(estimate_cmdline_utf16(&oversized_args) > WINDOWS_CMDLINE_MAX);

        let cwd = repo.to_string_lossy().to_string();
        let too_long = commit_with_options(&cwd, &batch_paths, "too long", Some(false), Some(WINDOWS_CMDLINE_MAX));
        assert!(too_long.is_err());
        assert_eq!(git_ok(&repo, &["diff", "--cached", "--name-only"]).unwrap().trim(), "staged-del.txt");

        // Asymmetric case: `git add` fits when staged deletions are omitted, while `git commit` exceeds the limit.
        let lit_small = literal_pathspec("small.txt");
        let lit_del = literal_pathspec("staged-del.txt");
        let add_est = estimate_cmdline_utf16(&["add", "-A", "--", &lit_small]);
        let commit_est = estimate_cmdline_utf16(&["commit", "-m", "asymmetric", "--", &lit_small, &lit_del]);
        assert!(add_est < commit_est);
        let asym_err = commit_with_options(
            &cwd,
            &["small.txt".into(), "staged-del.txt".into()],
            "asymmetric",
            Some(false),
            Some(add_est),
        );
        assert!(asym_err.is_err());
        assert_eq!(git_ok(&repo, &["diff", "--cached", "--name-only"]).unwrap().trim(), "staged-del.txt");

        // Primary path on Git >= 2.26 streams all paths (and staged deletions) through stdin.
        let mut all_paths = batch_paths.clone();
        all_paths.push("staged-del.txt".into());
        commit(&cwd, &all_paths, "batch commit via stdin").unwrap();

        let head_tree = git_ok(&repo, &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap();
        let committed: std::collections::HashSet<&str> = head_tree.lines().collect();
        assert_eq!(committed.len(), 362);
        assert!(!committed.contains("staged-del.txt"));
        for p in &batch_paths {
            assert!(committed.contains(p.as_str()), "missing committed path {p}");
        }
        let st_lines: Vec<String> = git_ok(&repo, &["status", "--porcelain"])
            .unwrap()
            .lines()
            .map(|l| l.trim().to_string())
            .collect();
        assert_eq!(st_lines, vec!["M small.txt", "M untouched.txt"]);
    }

    #[test]
    fn changes_reports_upstream_ahead_behind() {
        assert_eq!(parse_status_branch_track("## No commits yet on main"), (None, None));
        assert_eq!(parse_status_branch_track("## HEAD (no branch)"), (None, None));
        assert_eq!(parse_status_branch_track("## main"), (None, None));
        assert_eq!(parse_status_branch_track("## main...origin/main"), (Some(0), Some(0)));
        assert_eq!(parse_status_branch_track("## main...origin/main [ahead 2]"), (Some(2), Some(0)));
        assert_eq!(parse_status_branch_track("## main...origin/main [behind 3]"), (Some(0), Some(3)));
        assert_eq!(parse_status_branch_track("## main...origin/main [ahead 2, behind 3]"), (Some(2), Some(3)));
        assert_eq!(parse_status_branch_track("## main...origin/main [gone]"), (None, None));
        assert_eq!(parse_status_branch_track("## main...origin/main [ahead 1, gone]"), (None, None));

        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        let repo = tmp.path().join("repo");
        let other = tmp.path().join("other");

        let run_in = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };

        std::fs::create_dir_all(&remote).unwrap();
        run_in(&remote, &["init", "--bare", "-q", "-b", "main"]);
        std::fs::create_dir_all(&repo).unwrap();
        run_in(&repo, &["init", "-q", "-b", "main"]);
        run_in(&repo, &["config", "user.email", "t@t"]);
        run_in(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run_in(&repo, &["add", "a.txt"]);
        run_in(&repo, &["commit", "-qm", "init"]);

        let cwd = repo.to_string_lossy().to_string();
        let no_upstream = changes_with(&cwd, false, None).unwrap();
        assert!(no_upstream["ahead"].is_null());
        assert!(no_upstream["behind"].is_null());

        run_in(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
        run_in(&repo, &["push", "-q", "-u", "origin", "main"]);

        let synced = changes_with(&cwd, false, None).unwrap();
        assert_eq!(synced["ahead"], 0);
        assert_eq!(synced["behind"], 0);

        // Second clone pushes a remote commit while local also creates a divergent commit.
        let clone_out = std::process::Command::new("git")
            .args(["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(clone_out.status.success());
        run_in(&other, &["config", "user.email", "t@t"]);
        run_in(&other, &["config", "user.name", "t"]);
        std::fs::write(other.join("b.txt"), "remote\n").unwrap();
        run_in(&other, &["add", "b.txt"]);
        run_in(&other, &["commit", "-qm", "remote commit"]);
        run_in(&other, &["push", "-q", "origin", "main"]);

        std::fs::write(repo.join("a.txt"), "local\n").unwrap();
        run_in(&repo, &["add", "a.txt"]);
        run_in(&repo, &["commit", "-qm", "local commit"]);
        run_in(&repo, &["fetch", "-q", "origin"]);

        let diverged = changes_with(&cwd, false, None).unwrap();
        assert_eq!(diverged["ahead"], 1);
        assert_eq!(diverged["behind"], 1);

        run_in(&repo, &["reset", "--hard", "-q", "origin/main~1"]);
        let behind_only = changes_with(&cwd, false, None).unwrap();
        assert_eq!(behind_only["ahead"], 0);
        assert_eq!(behind_only["behind"], 1);
    }

    #[test]
    fn changes_with_single_path_preserves_rename_from_either_side() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(repo).output().unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("old.txt"), "hello\nworld\n").unwrap();
        run(&["add", "old.txt"]);
        run(&["commit", "-qm", "init"]);
        run(&["mv", "old.txt", "new.txt"]);

        let cwd = repo.to_string_lossy().to_string();
        for side in ["new.txt", "old.txt"] {
            let ch = changes_with(&cwd, true, Some(&[side.into()])).unwrap();
            let files = ch["files"].as_array().unwrap();
            assert_eq!(files.len(), 1, "side={side}: {files:?}");
            assert_eq!(files[0]["path"], "new.txt");
            assert_eq!(files[0]["oldPath"], "old.txt");
            assert!(files[0]["status"].as_str().unwrap().contains('R'));
            assert!(files[0]["diff"].as_str().unwrap().contains("rename from old.txt"));
        }

        // Also when renamed and modified in working tree
        std::fs::write(repo.join("new.txt"), "hello\nworld\nmore\n").unwrap();
        for side in ["new.txt", "old.txt"] {
            let ch = changes_with(&cwd, true, Some(&[side.into()])).unwrap();
            let files = ch["files"].as_array().unwrap();
            assert_eq!(files.len(), 1, "modified side={side}: {files:?}");
            assert_eq!(files[0]["path"], "new.txt");
            assert_eq!(files[0]["oldPath"], "old.txt");
            assert!(files[0]["diff"].as_str().unwrap().contains("+more"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn discard_and_blob_preserve_literal_backslash_on_unix() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("a")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a/b.txt"), "slash v1\n").unwrap();
        std::fs::write(repo.join(r"a\b.txt"), "backslash v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        std::fs::write(repo.join("a/b.txt"), "slash dirty\n").unwrap();
        std::fs::write(repo.join(r"a\b.txt"), "backslash dirty\n").unwrap();
        let cwd = repo.to_string_lossy().to_string();

        assert_eq!(blob(&cwd, r"a\b.txt", "HEAD").unwrap()["text"], "backslash v1\n");
        discard(&cwd, &[r"a\b.txt".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join(r"a\b.txt")).unwrap(), "backslash v1\n");
        assert_eq!(std::fs::read_to_string(repo.join("a/b.txt")).unwrap(), "slash dirty\n");
    }

    #[test]
    fn commit_preserves_real_index_on_hook_failure_and_works_on_unborn_and_worktree() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let hooks_dir = d.path().join("hooks");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let hook_path = hooks_dir.join("pre-commit");
        std::fs::write(&hook_path, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook_path, perms).unwrap();
        }

        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        // 1. Unborn repo: initial commit of one file leaves second untracked file untouched
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        run(&repo, &["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("first.txt"), "one\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "later\n").unwrap();
        let cwd = repo.to_string_lossy().to_string();
        commit(&cwd, &["first.txt".into()], "initial commit").unwrap();
        assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "?? untracked.txt");

        // 2. Partial hunk staged + failing pre-commit hook: real index stays untouched
        std::fs::write(repo.join("partial.txt"), "hunk1\na\nb\nc\nd\ne\nf\n").unwrap();
        run(&repo, &["add", "partial.txt"]);
        run(&repo, &["commit", "-qm", "add partial"]);
        // Stage only line 1 change using `git add -p` style index update: modify line 1, stage, then modify line 7
        std::fs::write(repo.join("partial.txt"), "hunk1-staged\na\nb\nc\nd\ne\nf\n").unwrap();
        run(&repo, &["add", "partial.txt"]);
        std::fs::write(repo.join("partial.txt"), "hunk1-staged\na\nb\nc\nd\ne\nf-unstaged\n").unwrap();
        let cached_before = git_ok(&repo, &["diff", "--cached", "partial.txt"]).unwrap();
        assert!(cached_before.contains("+hunk1-staged") && !cached_before.contains("+f-unstaged"));

        let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
        run(&repo, &["config", "core.hooksPath", &hooks_fwd]);
        let err = commit(&cwd, &["partial.txt".into(), "untracked.txt".into()], "should fail").unwrap_err();
        let _ = err;
        let cached_after = git_ok(&repo, &["diff", "--cached", "partial.txt"]).unwrap();
        assert_eq!(cached_after, cached_before);
        let status_after = git_ok(&repo, &["status", "--porcelain"]).unwrap();
        assert!(status_after.contains("MM partial.txt"), "{status_after}");
        assert!(status_after.contains("?? untracked.txt"), "{status_after}");

        // 3. Linked worktree commit succeeds cleanly without touching unrelated staged changes
        run(&repo, &["config", "--unset", "core.hooksPath"]);
        let wt = d.path().join("wt-feature");
        run(&repo, &["worktree", "add", "-q", "-b", "feature", wt.to_str().unwrap()]);
        std::fs::write(wt.join("wt_keep.txt"), "keep staged\n").unwrap();
        run(&wt, &["add", "wt_keep.txt"]);
        std::fs::write(wt.join("wt_commit.txt"), "commit me\n").unwrap();
        let wt_cwd = wt.to_string_lossy().to_string();
        commit(&wt_cwd, &["wt_commit.txt".into()], "commit in worktree").unwrap();
        assert_eq!(git_ok(&wt, &["status", "--porcelain"]).unwrap().trim(), "A  wt_keep.txt");
        assert_eq!(blob(&wt_cwd, "wt_commit.txt", "HEAD").unwrap()["text"], "commit me\n");
    }

    #[test]
    fn commit_preserves_concurrently_staged_changes_during_hook() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let hooks_dir = d.path().join("hooks");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        run(&repo, &["config", "core.autocrlf", "false"]);

        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        std::fs::write(repo.join("b.txt"), "b1\n").unwrap();
        std::fs::write(repo.join("keep.txt"), "k1\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-qm", "init"]);

        std::fs::write(repo.join("keep.txt"), "k-staged\n").unwrap();
        run(&repo, &["add", "keep.txt"]);
        std::fs::write(repo.join("a.txt"), "v2\n").unwrap();
        std::fs::write(repo.join("b.txt"), "b2\n").unwrap();

        let repo_fwd = repo.to_string_lossy().replace('\\', "/");
        let a_fwd = repo.join("a.txt").to_string_lossy().replace('\\', "/");
        let hook_path = hooks_dir.join("pre-commit");
        std::fs::write(
            &hook_path,
            format!(
                "#!/bin/sh\nunset GIT_INDEX_FILE\nprintf 'v3-concurrent\\n' > \"{a_fwd}\"\ngit -C \"{repo_fwd}\" add a.txt\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook_path, perms).unwrap();
        }
        let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
        run(&repo, &["config", "core.hooksPath", &hooks_fwd]);

        let cwd = repo.to_string_lossy().to_string();
        let res = commit(&cwd, &["a.txt".into(), "b.txt".into()], "commit v2").unwrap();
        assert!(res["commit"].as_str().is_some_and(|s| !s.is_empty()), "{res}");
        assert!(res.get("indexSyncWarning").is_none(), "{res}");

        // HEAD received v2 for a.txt and b2 for b.txt; real index preserved v3-concurrent for a.txt and k-staged for keep.txt
        assert_eq!(blob(&cwd, "a.txt", "HEAD").unwrap()["text"], "v2\n");
        assert_eq!(blob(&cwd, "b.txt", "HEAD").unwrap()["text"], "b2\n");
        assert_eq!(git_ok(&repo, &["show", ":a.txt"]).unwrap(), "v3-concurrent\n");
        assert_eq!(git_ok(&repo, &["show", ":b.txt"]).unwrap(), "b2\n");
        assert_eq!(git_ok(&repo, &["show", ":keep.txt"]).unwrap(), "k-staged\n");
    }

    #[test]
    fn commit_returns_created_commit_when_real_index_is_locked() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let hooks_dir = d.path().join("hooks");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["config", "user.email", "t@t"]);
        run(&repo, &["config", "user.name", "t"]);
        run(&repo, &["config", "core.autocrlf", "false"]);

        std::fs::write(repo.join("f.txt"), "v1\n").unwrap();
        run(&repo, &["add", "f.txt"]);
        run(&repo, &["commit", "-qm", "init"]);
        std::fs::write(repo.join("f.txt"), "v2\n").unwrap();

        let idx_rel = git_ok(&repo, &["rev-parse", "--git-path", "index"]).unwrap();
        let lock_path = repo.join(format!("{}.lock", idx_rel.trim()));
        let lock_fwd = lock_path.to_string_lossy().replace('\\', "/");
        let hook_path = hooks_dir.join("pre-commit");
        std::fs::write(&hook_path, format!("#!/bin/sh\n: > \"{lock_fwd}\"\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook_path, perms).unwrap();
        }
        let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
        run(&repo, &["config", "core.hooksPath", &hooks_fwd]);

        let cwd = repo.to_string_lossy().to_string();
        let res = commit(&cwd, &["f.txt".into()], "commit with lock").unwrap();
        let _ = std::fs::remove_file(&lock_path);
        let head = git_ok(&repo, &["rev-parse", "--short", "HEAD"]).unwrap();
        assert_eq!(res["commit"].as_str(), Some(head.trim()));
        assert!(res["indexSyncWarning"].as_str().is_some_and(|s| !s.is_empty()), "{res}");
        assert_eq!(blob(&cwd, "f.txt", "HEAD").unwrap()["text"], "v2\n");
    }

    #[test]
    fn restore_checkpoint_restores_modified_and_deletes_new_files_without_touching_ignored() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(repo.join("keep.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        std::fs::write(repo.join("ignored.log"), "secret\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();
        let ref_base = "refs/yi/checkpoints/test-s/t1-base";
        capture_checkpoint(&cwd, ref_base).unwrap();

        std::fs::write(repo.join("keep.txt"), "v2-bad\n").unwrap();
        std::fs::write(repo.join("added.txt"), "extra\n").unwrap();

        let restored = restore_checkpoint(&cwd, ref_base, None).unwrap();
        assert!(restored >= 2, "expected >=2 restored paths, got {restored}");
        assert_eq!(std::fs::read_to_string(repo.join("keep.txt")).unwrap(), "v1\n");
        assert!(!repo.join("added.txt").exists());
        assert_eq!(std::fs::read_to_string(repo.join("ignored.log")).unwrap(), "secret\n");
    }

    #[test]
    fn merge_keep_conflicts_reports_status_and_aborts_cleanly() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        run(&["checkout", "-qb", "feat"]);
        std::fs::write(repo.join("shared.txt"), "feat-version\n").unwrap();
        run(&["commit", "-qam", "feat change"]);

        run(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("shared.txt"), "main-version\n").unwrap();
        run(&["commit", "-qam", "main change"]);

        let cwd = repo.to_string_lossy().to_string();
        let res = merge_with(&cwd, "feat", None, false, None, true).unwrap();
        assert_eq!(res["conflicts"], true);
        assert_eq!(res["operation"], "merge");

        let st = conflict_status(&cwd).unwrap();
        assert_eq!(st["inConflict"], true);
        assert_eq!(st["operation"], "merge");
        assert_eq!(st["files"][0], "shared.txt");

        let ab = conflict_abort(&cwd).unwrap();
        assert_eq!(ab["aborted"], "merge");
        let st2 = conflict_status(&cwd).unwrap();
        assert_eq!(st2["inConflict"], false);
        assert_eq!(std::fs::read_to_string(repo.join("shared.txt")).unwrap(), "main-version\n");
    }

    #[test]
    fn generate_commit_msg_summarizes_changes() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        std::fs::write(repo.join("docs/guide.md"), "updated\n").unwrap();
        let cwd = repo.to_string_lossy().to_string();
        let res = generate_commit_msg(&cwd, None).unwrap();
        let msg = res["message"].as_str().unwrap();
        assert!(msg.starts_with("docs(docs):"), "unexpected msg: {msg}");
    }

    #[test]
    fn merge_preview_and_worktreeless_merge_do_not_disturb_dirty_main_checkout() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        // Create target branch `release` (unchecked out later), an FF branch `feat-ff`, and a divergent `feat` branch
        run(&["checkout", "-qb", "release"]);
        std::fs::write(repo.join("rel.txt"), "rel1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "release commit"]);

        run(&["checkout", "-qb", "feat-ff", "release"]);
        std::fs::write(repo.join("ff.txt"), "ff1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feat: fast-forward"]);

        run(&["checkout", "-qb", "feat", "main"]);
        std::fs::write(repo.join("feat.txt"), "feat1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feat: add feat.txt"]);

        // Dirty the main checkout on `main`
        run(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("dirty.txt"), "uncommitted\n").unwrap();

        let cwd = repo.to_string_lossy().to_string();

        // Fast-forward worktree-less merge works on ALL Git versions even when `main` is dirty
        let pv_ff = merge_preview(&cwd, "feat-ff", Some("release"), "merge").unwrap();
        assert_eq!(pv_ff["canFastForward"], true);
        assert_eq!(pv_ff["commitsAhead"], 1);
        assert_eq!(pv_ff["hasConflicts"], false);
        let m_ff = merge_with(&cwd, "feat-ff", Some("release"), false, None, false).unwrap();
        assert_eq!(m_ff["fastForward"], true);
        assert_eq!(m_ff["worktreeless"], true);
        assert_eq!(git_ok(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(), "main");
        assert_eq!(git_ok(&repo, &["show", "release:ff.txt"]).unwrap(), "ff1\n");

        // Divergent preview & worktree-less 3-way merge (requires Git >= 2.38)
        let pv = merge_preview(&cwd, "feat", Some("release"), "merge").unwrap();
        assert_eq!(pv["sameBranch"], false);
        assert_eq!(pv["alreadyUpToDate"], false);
        assert_eq!(pv["commitsAhead"], 1);
        assert_eq!(pv["commitsBehind"], 2);
        assert_eq!(pv["canFastForward"], false);
        assert_eq!(pv["commitSubjects"][0], "feat: add feat.txt");
        assert_eq!(pv["hasConflicts"], false);
        assert_eq!(pv["targetDirtyCount"], 0);

        if supports_merge_tree_write_tree(&repo) {
            let m = merge_with(&cwd, "feat", Some("release"), false, None, false).unwrap();
            assert_eq!(m["alreadyUpToDate"], false);
            assert_eq!(m["worktreeless"], true);
            assert_eq!(git_ok(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(), "main");
            assert_eq!(std::fs::read_to_string(repo.join("dirty.txt")).unwrap(), "uncommitted\n");
            assert_eq!(git_ok(&repo, &["show", "release:feat.txt"]).unwrap(), "feat1\n");
            assert_eq!(git_ok(&repo, &["show", "release:rel.txt"]).unwrap(), "rel1\n");

            // Second merge is already up to date
            let m2 = merge_with(&cwd, "feat", Some("release"), false, None, false).unwrap();
            assert_eq!(m2["alreadyUpToDate"], true);
        }
    }

    #[test]
    fn worktreeless_squash_and_conflict_preview_behave_safely() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        run(&["checkout", "-qb", "release"]);
        std::fs::write(repo.join("shared.txt"), "release-line\n").unwrap();
        run(&["commit", "-qam", "release edit"]);

        run(&["checkout", "-qb", "feat-conflict", "main"]);
        std::fs::write(repo.join("shared.txt"), "feat-line\n").unwrap();
        run(&["commit", "-qam", "feat conflict edit"]);

        run(&["checkout", "-qb", "feat-clean", "release"]);
        std::fs::write(repo.join("clean.txt"), "ok\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feat: clean addition"]);

        run(&["checkout", "-q", "main"]);
        let cwd = repo.to_string_lossy().to_string();

        // Conflict preview & safe abort without moving release
        let rel_before = git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap();
        let pv = merge_preview(&cwd, "feat-conflict", Some("release"), "merge").unwrap();
        if supports_merge_tree_write_tree(&repo) {
            assert_eq!(pv["conflictCheckSupported"], true);
            assert_eq!(pv["hasConflicts"], true);
            assert_eq!(pv["conflictFiles"][0], "shared.txt");
        }
        let err = merge_with(&cwd, "feat-conflict", Some("release"), false, None, false).unwrap_err();
        let app = err.downcast_ref::<AppError>().unwrap();
        assert_eq!(app.detail.as_ref().map(|d| d.key.as_str()), Some("git.mergeConflictAborted"));
        assert_eq!(git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap(), rel_before);

        // Worktree-less squash into release creates 1-parent commit with custom message
        let sq = merge_with(&cwd, "feat-clean", Some("release"), true, Some("feat: squashed clean"), false).unwrap();
        assert_eq!(sq["alreadyUpToDate"], false);
        assert_eq!(
            git_ok(&repo, &["log", "-1", "--format=%s", "refs/heads/release"]).unwrap().trim(),
            "feat: squashed clean"
        );
        // Repeating the identical squash produces same tree -> alreadyUpToDate (no empty commit)
        let rel_after = git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap();
        if supports_merge_tree_write_tree(&repo) {
            let pv_after = merge_preview(&cwd, "feat-clean", Some("release"), "merge").unwrap();
            assert_eq!(pv_after["alreadyUpToDate"], true);
            assert_eq!(pv_after["commitsAhead"], 0);
        }
        let sq2 = merge_with(&cwd, "feat-clean", Some("release"), true, Some("feat: empty"), false).unwrap();
        assert_eq!(sq2["alreadyUpToDate"], true);
        assert_eq!(git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap(), rel_after);
    }

    #[test]
    fn push_explicit_branch_uses_branch_specific_upstream_remote_and_ref() {
        let d = tempfile::tempdir().unwrap();
        let remote_bare = d.path().join("upstream.git");
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&remote_bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git(&remote_bare, &["init", "--bare", "-q"]).unwrap().status.success());

        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        let bare_str = remote_bare.to_string_lossy().to_string();
        run(&["remote", "add", "upstream", &bare_str]);
        run(&["checkout", "-qb", "local-rel"]);
        std::fs::write(repo.join("rel.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "rel init"]);
        run(&["push", "-u", "upstream", "refs/heads/local-rel:refs/heads/release-v2"]);

        // Add another commit on local-rel, then switch back to main
        std::fs::write(repo.join("rel.txt"), "v2\n").unwrap();
        run(&["commit", "-qam", "rel v2"]);
        let expected_oid = git_ok(&repo, &["rev-parse", "refs/heads/local-rel"]).unwrap();
        run(&["checkout", "-q", "main"]);

        let cwd = repo.to_string_lossy().to_string();
        let res = push_with(&cwd, None, Some("local-rel"), false, false).unwrap();
        assert_eq!(res["remote"], "upstream");
        assert_eq!(res["branch"], "local-rel");
        let pushed_oid = git_ok(&remote_bare, &["rev-parse", "refs/heads/release-v2"]).unwrap();
        assert_eq!(pushed_oid, expected_oid);
    }

    #[test]
    fn push_with_rejects_arbitrary_urls_ext_and_unconfigured_remotes() {
        let d = tempfile::tempdir().unwrap();
        let remote_bare = d.path().join("origin.git");
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&remote_bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git(&remote_bare, &["init", "--bare", "-q"]).unwrap().status.success());

        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        let bare_str = remote_bare.to_string_lossy().to_string();
        run(&["remote", "add", "origin", &bare_str]);

        let cwd = repo.to_string_lossy().to_string();
        for bad in [
            "https://evil.example/exfil.git",
            "file:///tmp/evil.git",
            "ext::sh -c id",
            "/tmp/local-path.git",
            "--upload-pack=sh",
            "unconfigured-remote",
        ] {
            let err = push_with(&cwd, Some(bad), None, false, false).unwrap_err();
            let app = err.downcast_ref::<AppError>().expect("AppError expected");
            assert_eq!(app.code, error_codes::INVALID_PARAMS, "push remote={bad}");
            assert_eq!(
                app.detail.as_ref().map(|d| d.key.as_str()),
                Some("git.invalidRemoteName"),
                "push remote={bad}"
            );

            let fetch_err = fetch(&cwd, Some(bad), false).unwrap_err();
            let fetch_app = fetch_err.downcast_ref::<AppError>().expect("AppError expected");
            assert_eq!(fetch_app.code, error_codes::INVALID_PARAMS, "fetch remote={bad}");
            assert_eq!(
                fetch_app.detail.as_ref().map(|d| d.key.as_str()),
                Some("git.invalidRemoteName"),
                "fetch remote={bad}"
            );
        }

        // Valid configured remote still succeeds for both push and fetch
        let ok = push_with(&cwd, Some("origin"), None, false, false).unwrap();
        assert_eq!(ok["remote"], "origin");
        fetch(&cwd, Some("origin"), false).unwrap();
    }

    #[test]
    fn local_tracking_remote_dot_is_ignored_as_remote_upstream() {
        let d = tempfile::tempdir().unwrap();
        let remote_bare = d.path().join("origin.git");
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&remote_bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git(&remote_bare, &["init", "--bare", "-q"]).unwrap().status.success());

        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        // Track local branch `main` (`branch.rel-local.remote = "."`) with no real remote yet
        run(&["checkout", "-qb", "rel-local", "--track", "main"]);
        std::fs::write(repo.join("rel.txt"), "r1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "rel commit"]);
        run(&["checkout", "-qb", "feat", "rel-local"]);
        std::fs::write(repo.join("f.txt"), "f1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feat commit"]);

        let cwd = repo.to_string_lossy().to_string();
        let pv = merge_preview(&cwd, "feat", Some("rel-local"), "merge").unwrap();
        assert_eq!(pv["targetHasUpstream"], false);
        assert!(pv["targetUpstream"].is_null());
        assert_eq!(pv["hasRemote"], false);

        // Once a real remote is added, pushing `rel-local` must push to `origin`, NOT `.` (which would overwrite `main`)
        let main_before = git_ok(&repo, &["rev-parse", "refs/heads/main"]).unwrap();
        let bare_str = remote_bare.to_string_lossy().to_string();
        run(&["remote", "add", "origin", &bare_str]);
        let pushed = push_with(&cwd, None, Some("rel-local"), false, false).unwrap();
        assert_eq!(pushed["remote"], "origin");
        assert_eq!(git_ok(&repo, &["rev-parse", "refs/heads/main"]).unwrap(), main_before);
        let rel_oid = git_ok(&repo, &["rev-parse", "refs/heads/rel-local"]).unwrap();
        assert_eq!(git_ok(&remote_bare, &["rev-parse", "refs/heads/rel-local"]).unwrap(), rel_oid);
    }

    #[test]
    fn non_conflict_checked_out_merge_failure_surfaces_real_git_error() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        // Create an orphan branch with unrelated history
        run(&["checkout", "--orphan", "orphan-br"]);
        run(&["rm", "-rf", "."]);
        std::fs::write(repo.join("orphan.txt"), "o1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "orphan init"]);
        run(&["checkout", "-q", "main"]);

        let cwd = repo.to_string_lossy().to_string();
        for (squash, keep) in [(false, false), (false, true), (true, false), (true, true)] {
            let err = merge_with(&cwd, "orphan-br", None, squash, None, keep).unwrap_err();
            let app_key = err
                .downcast_ref::<AppError>()
                .and_then(|a| a.detail.as_ref())
                .map(|d| d.key.as_str());
            assert_ne!(app_key, Some("git.mergeConflictAborted"), "non-conflict failure must not be misclassified as conflict");
            assert!(
                err.to_string().to_ascii_lowercase().contains("unrelated"),
                "expected real git error, got: {err}"
            );
        }

        // Non-conflict failure 2: pre-merge-commit hook rejects a clean non-FF merge after MERGE_HEAD is written
        run(&["checkout", "-qb", "feat-clean"]);
        std::fs::write(repo.join("feat.txt"), "f1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "feat commit"]);
        run(&["checkout", "-qb", "release", "main"]);
        std::fs::write(repo.join("rel.txt"), "r1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "rel commit"]);
        run(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("main2.txt"), "m2\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "main commit"]);

        let hook_path = repo.join(".git").join("hooks").join("pre-merge-commit");
        std::fs::write(&hook_path, "#!/bin/sh\necho hook_rejected_merge >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook_path, perms).unwrap();
        }
        for keep in [false, true] {
            let err = merge_with(&cwd, "feat-clean", None, false, None, keep).unwrap_err();
            let app_key = err
                .downcast_ref::<AppError>()
                .and_then(|a| a.detail.as_ref())
                .map(|d| d.key.as_str());
            assert_ne!(app_key, Some("git.mergeConflictAborted"), "hook rejection must not be misclassified as conflict");
            assert!(
                err.to_string().contains("hook_rejected_merge"),
                "expected hook error output, got: {err}"
            );
            assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty(), "working tree must stay clean after hook failure");
            assert!(active_conflict_op(&repo).is_none(), "MERGE_HEAD must be cleared after hook failure");
        }
        let _ = std::fs::remove_file(&hook_path);

        // Non-conflict failure 3: commit.gpgsign=true signing failure on unchecked-out target fallback path
        // must surface the real error, leave the working tree clean, and restore main repo back to `main`.
        run(&["config", "commit.gpgsign", "true"]);
        run(&["config", "gpg.program", "nonexistent-gpg-binary-for-test"]);
        for squash in [false, true] {
            let err = merge_with(&cwd, "feat-clean", Some("release"), squash, Some("squash msg"), false).unwrap_err();
            let app_key = err
                .downcast_ref::<AppError>()
                .and_then(|a| a.detail.as_ref())
                .map(|d| d.key.as_str());
            assert_ne!(app_key, Some("git.mergeConflictAborted"), "gpg failure must not be misclassified as conflict");
            assert_eq!(
                git_ok(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(),
                "main",
                "main repo must be restored back to original branch after fallback failure"
            );
            assert!(
                git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty(),
                "main repo working tree must stay clean after fallback failure (squash={squash})"
            );
            assert!(active_conflict_op(&repo).is_none(), "no leftover merge/squash metadata after fallback failure");
        }
    }
}
