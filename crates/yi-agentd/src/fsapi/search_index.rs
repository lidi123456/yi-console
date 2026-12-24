use super::dir_not_found;
use anyhow::Result;
use serde_json::{json, Value};

struct FileCacheEntry {
    key: String,
    fetched: std::time::Instant,
    files: std::sync::Arc<Vec<String>>,
}

struct FileInFlight {
    done: std::sync::Mutex<Option<std::sync::Arc<Vec<String>>>>,
    cv: std::sync::Condvar,
}

struct InFlightGuard {
    key: String,
    slot: std::sync::Arc<FileInFlight>,
    completed: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(map) = FILE_INFLIGHT.lock().unwrap().as_mut() {
                if map.get(&self.key).is_some_and(|s| std::sync::Arc::ptr_eq(s, &self.slot)) {
                    map.remove(&self.key);
                }
            }
            self.slot.cv.notify_all();
        }
    }
}

/// Bounded 8-entry LRU cache of file lists under directories
static FILE_CACHE: std::sync::Mutex<Vec<FileCacheEntry>> = std::sync::Mutex::new(Vec::new());
static FILE_INFLIGHT: std::sync::Mutex<Option<std::collections::HashMap<String, std::sync::Arc<FileInFlight>>>> =
    std::sync::Mutex::new(None);

const FILE_CACHE_CAP: usize = 8;
const FILE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(20);
const SKIP_DIRS: [&str; 9] = [".git", "node_modules", "target", "dist", "build", ".venv", "__pycache__", ".next", ".gradle"];
const MAX_FILES: usize = 50_000;

fn cached_file_list(key: &str) -> Option<std::sync::Arc<Vec<String>>> {
    let mut cache = FILE_CACHE.lock().unwrap();
    let idx = cache.iter().position(|e| e.key == key)?;
    if cache[idx].fetched.elapsed() >= FILE_CACHE_TTL {
        cache.remove(idx);
        return None;
    }
    let entry = cache.remove(idx);
    let files = entry.files.clone();
    cache.push(entry);
    Some(files)
}

/// List files under root (relative paths, /-separated). git repos use git ls-files (respecting .gitignore); otherwise walk the tree ourselves
pub(crate) fn file_list(root: &std::path::Path) -> std::sync::Arc<Vec<String>> {
    let key = root.display().to_string();
    loop {
        if let Some(hit) = cached_file_list(&key) {
            return hit;
        }
        let (slot, is_leader) = {
            let mut inflight = FILE_INFLIGHT.lock().unwrap();
            let map = inflight.get_or_insert_with(std::collections::HashMap::new);
            if let Some(existing) = map.get(&key) {
                (existing.clone(), false)
            } else {
                let s = std::sync::Arc::new(FileInFlight {
                    done: std::sync::Mutex::new(None),
                    cv: std::sync::Condvar::new(),
                });
                map.insert(key.clone(), s.clone());
                (s, true)
            }
        };
        if !is_leader {
            let mut guard = slot.done.lock().unwrap();
            while guard.is_none() {
                // Stop waiting if leader cleaned up without storing a result (e.g. panic)
                let still_running = FILE_INFLIGHT
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|m| m.get(&key))
                    .is_some_and(|s| std::sync::Arc::ptr_eq(s, &slot));
                if !still_running {
                    break;
                }
                guard = slot.cv.wait(guard).unwrap();
            }
            if let Some(files) = guard.as_ref() {
                return files.clone();
            }
            continue;
        }

        let mut cleanup = InFlightGuard {
            key: key.clone(),
            slot: slot.clone(),
            completed: false,
        };
        let list = std::sync::Arc::new(git_files(root).unwrap_or_else(|| walk_files(root)));
        {
            let mut cache = FILE_CACHE.lock().unwrap();
            if let Some(idx) = cache.iter().position(|e| e.key == key) {
                cache.remove(idx);
            } else if cache.len() >= FILE_CACHE_CAP {
                cache.remove(0);
            }
            cache.push(FileCacheEntry {
                key: key.clone(),
                fetched: std::time::Instant::now(),
                files: list.clone(),
            });
        }
        {
            let mut done = slot.done.lock().unwrap();
            *done = Some(list.clone());
        }
        if let Some(map) = FILE_INFLIGHT.lock().unwrap().as_mut() {
            if map.get(&key).is_some_and(|s| std::sync::Arc::ptr_eq(s, &slot)) {
                map.remove(&key);
            }
        }
        cleanup.completed = true;
        slot.cv.notify_all();
        return list;
    }
}

#[cfg(test)]
pub(crate) fn invalidate_file_list_cache(root: &std::path::Path) {
    let key = root.display().to_string();
    FILE_CACHE.lock().unwrap().retain(|e| e.key != key);
}

fn git_files(root: &std::path::Path) -> Option<Vec<String>> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["ls-files", "-co", "--exclude-standard", "-z"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(root);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.stderr(std::process::Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .take(MAX_FILES)
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect(),
    )
}

fn walk_files(root: &std::path::Path) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < 12 && !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    stack.push((e.path(), depth + 1));
                }
            } else if let Ok(rel) = e.path().strip_prefix(root) {
                #[cfg(windows)]
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                #[cfg(not(windows))]
                let rel_str = rel.to_string_lossy().into_owned();
                out.push(rel_str);
                if out.len() >= MAX_FILES {
                    return out;
                }
            }
        }
    }
    out
}

/// Fuzzy match score: file name contains > path contains > characters in order; shorter ranks higher. None on no match
pub(super) fn score(path: &str, q: &str) -> Option<i64> {
    let p = path.to_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    let len = p.chars().count() as i64;
    if name.starts_with(q) {
        return Some(4000 - len);
    }
    if name.contains(q) {
        return Some(3000 - len);
    }
    if p.contains(q) {
        return Some(2000 - len);
    }
    let mut it = p.chars();
    for c in q.chars().filter(|c| !c.is_whitespace()) {
        it.find(|&x| x == c)?;
    }
    Some(1000 - len)
}

/// Fast shallow walk (depth <= 2) for dotfiles and gitignored root/config files not returned by `git ls-files`.
fn shallow_ignored_files(root: &std::path::Path, existing: &std::collections::HashSet<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < 2 && !SKIP_DIRS.contains(&name.as_str()) && name != ".git" {
                    stack.push((e.path(), depth + 1));
                }
            } else if ft.is_file() {
                if let Ok(rel) = e.path().strip_prefix(root) {
                    #[cfg(windows)]
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    #[cfg(not(windows))]
                    let rel_str = rel.to_string_lossy().into_owned();
                    if !existing.contains(rel_str.as_str()) {
                        out.push(rel_str);
                        if out.len() >= 1000 {
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

/// @ files in the input box: fuzzy-find files and directories by name under root
pub fn search(root: &str, query: &str, limit: usize) -> Result<Value> {
    let dir = crate::paths::expand(root);
    if !dir.is_dir() {
        return Err(dir_not_found(&dir));
    }
    let files = file_list(&dir);
    let q = query.trim().to_lowercase().replace('\\', "/");
    // Directories are derived from the file paths
    let mut dirs: std::collections::BTreeSet<&str> = Default::default();
    for f in files.iter() {
        let mut p = f.as_str();
        while let Some((parent, _)) = p.rsplit_once('/') {
            if !dirs.insert(parent) {
                break;
            }
            p = parent;
        }
    }
    let mut hits: Vec<(i64, String, bool, bool)> = vec![];
    if q.is_empty() {
        // With no input, return top-level directories and files
        hits.extend(dirs.iter().filter(|d| !d.contains('/')).map(|d| (0, (*d).to_string(), true, false)));
        hits.extend(files.iter().filter(|f| !f.contains('/')).map(|f| (0, f.clone(), false, false)));
    } else {
        hits.extend(dirs.iter().filter_map(|d| score(d, &q).map(|s| (s + 50, (*d).to_string(), true, false))));
        hits.extend(files.iter().filter_map(|f| score(f, &q).map(|s| (s, f.clone(), false, false))));
        // Second pass: include shallow gitignored files (e.g. `.env.local`, `.yi/worktree.yaml`) ranked below tracked files
        if hits.len() < limit {
            let existing: std::collections::HashSet<&str> = files.iter().map(|s| s.as_str()).collect();
            for extra in shallow_ignored_files(&dir, &existing) {
                if let Some(s) = score(&extra, &q) {
                    hits.push((s - 2500, extra, false, true));
                }
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    let list: Vec<Value> = hits
        .into_iter()
        .take(limit)
        .map(|(_, p, d, ignored)| {
            if ignored {
                json!({ "path": p, "isDir": d, "ignored": true })
            } else {
                json!({ "path": p, "isDir": d })
            }
        })
        .collect();
    Ok(json!(list))
}
