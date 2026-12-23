use super::branches::detect_default_branch;
use super::status_commit::{chunk_paths, expand_staged_rename_paths, FS};
use super::{
    check_paths, git, git_cmd, git_ok, is_safe_ref_token, literal_pathspec, repo_root, COUNT_MAX,
    DIFF_MAX, STATUS_MAX,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use yi_proto::{error_codes, AppError, ErrorDetail};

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
pub(super) fn parse_diff_git_header(line: &str) -> Option<String> {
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
pub(super) fn read_line_capped<R: std::io::BufRead>(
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

pub(super) fn inspect_untracked_file_with(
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

pub(super) fn empty_tree_oid(root: &Path) -> Result<String> {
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
