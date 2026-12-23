//! git operations for summarizing session changes: which files changed and their diffs, discarding changes, committing.

mod branches;
mod checkpoint;
mod naming;
mod review;
mod status_commit;
mod worktree;
#[cfg(test)]
mod tests;

pub use branches::{
    branch_delete, branch_diff, branches, branches_with, checkout, conflict_abort, conflict_status,
    fetch, merge, merge_preview, merge_with, pull, push, push_with, rebase, rebase_with,
};
#[allow(unused_imports)]
pub use checkpoint::{
    capture_checkpoint, capture_parented_snapshot_commit, collab_apply_three_way,
    collab_worker_diff, delete_ref, delete_refs, delete_session_checkpoints, diff_stat_refs,
    diff_stat_refs_filtered, ref_diff, restore_checkpoint, CollabApplyConflict, CollabApplyResult,
    CollabDiffFile, CollabDiffResult,
};
pub use naming::{
    current_branch, derive_semantic_branch, effective_allow_ai_session_rename,
    effective_allow_ai_worktree_rename, effective_session_auto_rename,
    effective_session_naming_prompt, effective_worktree_codename_style,
    effective_worktree_naming_mode, effective_worktree_naming_prompt,
    format_temporary_worktree_branch, has_custom_worktree_naming_prompt, has_upstream,
    is_strong_ascii_branch, parse_generated_branch_name, pick_worktree_codename, rename_branch,
    resolve_available_branch_name, sanitize_branch_slug, sanitize_worktree_folder_name,
    worktree_root, DEFAULT_SESSION_NAMING_PROMPT, DEFAULT_WORKTREE_NAMING_PROMPT,
    MAX_CUSTOM_NAMING_PROMPT_CHARS, TEMPORARY_BRANCH_PREFIX,
};
pub use review::review_scope;
pub use status_commit::{
    blob, changes, changes_with, commit, discard, generate_commit_msg, log, log_with, show,
};
#[allow(unused_imports)]
pub use worktree::{
    detect_existing_worktree, preflight_worktree_remove, worktree_add, worktree_add_session,
    worktree_add_with, worktree_is_clean_and_merged, worktree_prune, worktree_prune_excluding,
    worktree_prune_excluding_with_hook, worktree_remove, worktree_remove_best_effort,
    worktree_remove_in_repo, worktrees, worktrees_with,
};
pub(crate) use naming::worktree_repo_dir;
pub(crate) use worktree::{
    canonical_path_key, ensure_worktree_link_ignored, is_git_ignored, link_dir, norm_path_key,
    safe_worktree_dest,
};

use anyhow::{bail, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use worktree::native_worktree_path;
use yi_proto::{error_codes, AppError};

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

fn combine_git_output(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    [stdout, stderr].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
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
