use super::status_commit::{is_symlink_or_reparse, remove_file_readonly_retry};
use super::{
    check_paths, git, git_env, git_env_ok, git_ok, git_stdin, invalid_checkpoint_ref,
    is_valid_checkpoint_ref, literal_pathspec, not_git_repo, repo_root,
    CHECKPOINT_MAX_UNTRACKED_BYTES, CHECKPOINT_MAX_UNTRACKED_FILES, CHECKPOINT_PREFIX, DIFF_MAX,
    STATUS_MAX,
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;
use yi_proto::{error_codes, AppError};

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
