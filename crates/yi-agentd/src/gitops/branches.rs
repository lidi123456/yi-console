use super::review::inspect_untracked_file_with;
use super::status_commit::{count_lines, supports_merge_tree_write_tree, FS, RS};
use super::worktree::{native_worktree_path, worktrees_with};
use super::{
    branch_already_exists, branch_not_merged, check_paths, combine_git_output, git, git_ok,
    git_stdin_ok, invalid_base_ref, invalid_branch_name, invalid_remote_branch,
    invalid_remote_name, is_safe_ref_token, literal_pathspec, main_repo_root, not_git_repo,
    ref_not_found, repo_root, COUNT_MAX, DIFF_MAX, STATUS_MAX,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use yi_proto::{error_codes, AppError};

/// Detect the repository's default branch name (origin/HEAD -> local main/master -> origin/main|master -> current branch)
pub(super) fn detect_default_branch(root: &Path) -> Option<String> {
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
pub(super) fn parse_status_branch_track(header: &str) -> (Option<u64>, Option<u64>) {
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
pub(super) fn parse_track(track: &str) -> (Option<u64>, Option<u64>) {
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

pub(super) fn active_conflict_op(root: &Path) -> Option<&'static str> {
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
pub(super) fn untracked_diff(root: &Path, can_root: Option<&Path>, path: &str) -> String {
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
