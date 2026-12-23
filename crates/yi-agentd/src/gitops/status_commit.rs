use super::branches::{parse_status_branch_track, untracked_diff};
use super::naming::current_branch;
use super::review::empty_tree_oid;
use super::{
    check_paths, combine_git_output, git, git_env, git_env_ok, git_ok, git_stdin, git_stdin_ok,
    invalid_commit, invalid_path, is_valid_checkpoint_ref, literal_pathspec, not_git_repo,
    repo_root, COUNT_MAX, DIFF_MAX, IGNORED_MAX, STATUS_MAX,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;
use yi_proto::{error_codes, AppError};

/// Working tree changes relative to HEAD. Paths are relative to the repo root
pub fn changes(cwd: &str) -> Result<Value> {
    changes_with(cwd, true, None)
}

/// Expand requested paths with any staged rename/copy counterpart so `git status -- <paths>` still detects `R`/`C`.
pub(super) fn expand_staged_rename_paths(root: &Path, paths: &[String]) -> Vec<String> {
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
pub(super) fn count_lines(root: &Path, can_root: Option<&Path>, rel: &str) -> Option<u64> {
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
pub(super) const FS: char = '\x1f';
pub(super) const RS: char = '\x1e';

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

pub(super) fn is_symlink_or_reparse(m: &std::fs::Metadata) -> bool {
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

pub(super) fn remove_file_readonly_retry(p: &Path) -> std::io::Result<()> {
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
pub(super) fn chunk_paths<'a>(paths: &'a [&'a str]) -> Vec<&'a [&'a str]> {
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

pub(super) const WINDOWS_CMDLINE_MAX: usize = 32_767;

pub(super) fn parse_git_version(raw: &str) -> Option<(u32, u32)> {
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

pub(super) fn supports_merge_tree_write_tree(cwd: &Path) -> bool {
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

pub(super) fn estimate_cmdline_utf16(args: &[&str]) -> usize {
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

pub(super) fn commit_with_options(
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
