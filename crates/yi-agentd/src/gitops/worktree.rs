use super::branches::{detect_default_branch, parse_track};
use super::naming::{format_temporary_worktree_branch, resolve_available_branch_name, safe_name};
use super::status_commit::{FS, RS};
use super::{
    branch_already_exists, branch_not_found, branch_not_merged, git, git_ok, invalid_base_ref,
    invalid_branch_name, invalid_remote_branch, is_safe_ref_token, main_repo_root, not_git_repo,
    repo_root, worktree_not_found, worktree_repo_dir,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;
#[cfg(windows)]
use std::process::{Command, Stdio};
use yi_proto::{error_codes, AppError, ErrorDetail};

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
pub(super) fn native_worktree_path(raw: &str) -> String {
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
