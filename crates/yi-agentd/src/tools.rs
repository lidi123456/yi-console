//! Detect which AI coding tools are installed on this machine, and fix up the daemon's PATH.

use yi_proto::{DaemonSettings, SessionKind};
#[cfg(unix)]
use std::collections::HashMap;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;

#[cfg(any(unix, test))]
const SHELL_PATH_CACHE_VERSION: u32 = 1;

/// True once the daemon enters multi-threaded mode (right before creating the Tokio runtime).
/// After this point, `tools.rs` never calls `std::env::set_var` to avoid UB on Unix `getenv`/`setenv`.
static MULTITHREADED: AtomicBool = AtomicBool::new(false);

fn resolved_path_slot() -> &'static RwLock<Option<OsString>> {
    static SLOT: OnceLock<RwLock<Option<OsString>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

#[cfg(unix)]
fn resolved_login_env_slot() -> &'static RwLock<HashMap<String, String>> {
    static SLOT: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(HashMap::new()))
}

struct BgPathState {
    started: bool,
    path_ready: bool,
    env_ready: bool,
    bg_thread: Option<std::thread::ThreadId>,
}

fn bg_path_sync() -> &'static (Mutex<BgPathState>, Condvar) {
    static SYNC: OnceLock<(Mutex<BgPathState>, Condvar)> = OnceLock::new();
    SYNC.get_or_init(|| {
        (
            Mutex::new(BgPathState {
                started: false,
                path_ready: false,
                env_ready: false,
                bg_thread: None,
            }),
            Condvar::new(),
        )
    })
}

#[cfg(unix)]
fn mark_bg_path_ready() {
    let (lock, cvar) = bg_path_sync();
    let mut st = lock.lock().unwrap();
    st.path_ready = true;
    cvar.notify_all();
}

fn mark_bg_all_done() {
    let (lock, cvar) = bg_path_sync();
    let mut st = lock.lock().unwrap();
    st.path_ready = true;
    st.env_ready = true;
    st.bg_thread = None;
    cvar.notify_all();
}

#[cfg(unix)]
struct BgPathDoneGuard;

#[cfg(unix)]
impl Drop for BgPathDoneGuard {
    fn drop(&mut self) {
        mark_bg_all_done();
    }
}

fn is_bg_path_running() -> bool {
    let (lock, _) = bg_path_sync();
    let st = lock.lock().unwrap();
    st.started && !st.path_ready && st.bg_thread != Some(std::thread::current().id())
}

fn is_bg_env_running() -> bool {
    let (lock, _) = bg_path_sync();
    let st = lock.lock().unwrap();
    st.started && !st.env_ready && st.bg_thread != Some(std::thread::current().id())
}

/// Mark the process as multi-threaded (called right before creating the Tokio runtime).
/// Once set, PATH and login-env refreshes update thread-safe in-process slots only and never call `std::env::set_var`.
pub(crate) fn mark_multithreaded() {
    MULTITHREADED.store(true, Ordering::Release);
}

#[cfg(any(unix, test))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ShellRcStamp {
    path: String,
    exists: bool,
    mtime_secs: i64,
    mtime_nanos: u32,
    size: u64,
}

#[cfg(any(unix, test))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ShellPathCache {
    version: u32,
    shell: String,
    stamps: Vec<ShellRcStamp>,
    path: String,
}

#[cfg(unix)]
fn shell_path_cache_file() -> PathBuf {
    crate::paths::base_dir().join("shell-path.cache")
}

#[cfg(unix)]
fn current_unix_rc_stamps(home: &Path) -> Vec<ShellRcStamp> {
    collect_rc_stamps(home, &[Path::new("/etc/paths"), Path::new("/etc/paths.d")])
}

#[cfg(any(unix, test))]
fn stamp_rc_path(path: &Path) -> ShellRcStamp {
    let label = path.to_string_lossy().into_owned();
    match std::fs::metadata(path) {
        Ok(meta) => {
            let (mtime_secs, mtime_nanos) = match meta.modified() {
                Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                    Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
                    Err(e) => {
                        let d = e.duration();
                        (-(d.as_secs() as i64), d.subsec_nanos())
                    }
                },
                Err(_) => (0, 0),
            };
            ShellRcStamp {
                path: label,
                exists: true,
                mtime_secs,
                mtime_nanos,
                size: meta.len(),
            }
        }
        Err(_) => ShellRcStamp {
            path: label,
            exists: false,
            mtime_secs: 0,
            mtime_nanos: 0,
            size: 0,
        },
    }
}

#[cfg(any(unix, test))]
fn collect_rc_stamps(home: &Path, system_paths: &[&Path]) -> Vec<ShellRcStamp> {
    let mut out = Vec::with_capacity(10 + system_paths.len());
    for rel in [
        ".zshenv",
        ".zprofile",
        ".zshrc",
        ".bash_profile",
        ".bashrc",
        ".profile",
    ] {
        out.push(stamp_rc_path(&home.join(rel)));
    }
    out.push(stamp_rc_path(&home.join(".config").join("fish").join("config.fish")));
    for &sys in system_paths {
        out.push(stamp_rc_path(sys));
        if sys.is_dir() {
            if let Ok(rd) = std::fs::read_dir(sys) {
                let mut children: Vec<PathBuf> =
                    rd.filter_map(|e| e.ok().map(|entry| entry.path())).collect();
                children.sort();
                for child in children {
                    out.push(stamp_rc_path(&child));
                }
            }
        }
    }
    out
}

#[cfg(any(unix, test))]
const MAX_CACHED_PATH_LEN: usize = 64 * 1024;
#[cfg(any(unix, test))]
const MAX_SHELL_PATH_CACHE_FILE_BYTES: u64 = 128 * 1024;

#[cfg(any(unix, test))]
fn is_safe_cached_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CACHED_PATH_LEN
        && !s.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r'))
}

#[cfg(any(unix, test))]
fn read_shell_path_cache(
    cache_file: &Path,
    shell: &str,
    stamps: &[ShellRcStamp],
) -> Option<String> {
    let meta = std::fs::symlink_metadata(cache_file).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_SHELL_PATH_CACHE_FILE_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let raw = std::fs::read(cache_file).ok()?;
    let entry: ShellPathCache = serde_json::from_slice(&raw).ok()?;
    if entry.version == SHELL_PATH_CACHE_VERSION
        && entry.shell == shell
        && entry.stamps == stamps
        && is_safe_cached_path(&entry.path)
    {
        Some(entry.path)
    } else {
        None
    }
}

#[cfg(any(unix, test))]
fn write_shell_path_cache(
    cache_file: &Path,
    shell: &str,
    stamps: &[ShellRcStamp],
    path: &str,
) {
    if !is_safe_cached_path(path) {
        return;
    }
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = cache_file.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let payload = ShellPathCache {
        version: SHELL_PATH_CACHE_VERSION,
        shell: shell.to_string(),
        stamps: stamps.to_vec(),
        path: path.to_string(),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".shell-path.cache.tmp.{}.{}",
        std::process::id(),
        seq
    ));
    let write_ok = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.flush()?;
        Ok(())
    })();
    if write_ok.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, cache_file).is_err() {
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(cache_file);
            if std::fs::rename(&tmp, cache_file).is_ok() {
                return;
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

fn original_inherited_path() -> Vec<PathBuf> {
    static INHERITED: OnceLock<Vec<PathBuf>> = OnceLock::new();
    INHERITED
        .get_or_init(|| {
            std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default()
        })
        .clone()
}

fn build_merged_path(#[allow(unused_variables)] login_path: Option<&str>) -> Option<OsString> {
    let mut parts: Vec<PathBuf> = Vec::new();
    let inherited = original_inherited_path();

    #[cfg(unix)]
    let (inherited_front, inherited_sys) = split_unix_system_paths(inherited);
    #[cfg(windows)]
    let (inherited_front, inherited_sys) = (inherited, Vec::<PathBuf>::new());

    for p in inherited_front {
        push_unique(&mut parts, p);
    }

    if let Ok(extra) = std::env::var("YI_CONSOLE_PATH") {
        for p in std::env::split_paths(&extra) {
            push_unique(&mut parts, p);
        }
    }

    #[cfg(unix)]
    if let Some(login) = login_path {
        for p in std::env::split_paths(login) {
            push_unique(&mut parts, p);
        }
    }

    #[cfg(windows)]
    for p in registry_path() {
        push_unique(&mut parts, p);
    }

    let home = crate::paths::home();
    let mut common: Vec<PathBuf> = if cfg!(windows) {
        let appdata = std::env::var("APPDATA").unwrap_or_default();
        vec![
            home.join(".local").join("bin"),
            PathBuf::from(&appdata).join("npm"),
        ]
    } else if cfg!(target_os = "macos") {
        vec![
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/opt/homebrew/sbin"),
            PathBuf::from("/usr/local/bin"),
        ]
    } else {
        vec![
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            PathBuf::from("/usr/local/bin"),
        ]
    };
    common.extend(crate::agents::AgentRegistry::new(false).common_install_dirs(&home));
    for p in common {
        if p.is_dir() {
            push_unique(&mut parts, p);
        }
    }
    for p in inherited_sys {
        push_unique(&mut parts, p);
    }
    std::env::join_paths(parts).ok()
}

fn apply_resolved_path(joined: OsString) {
    if joined.as_encoded_bytes().contains(&0) {
        return;
    }
    if let Ok(mut slot) = resolved_path_slot().write() {
        *slot = Some(joined.clone());
    }
    // Only mutate the process environment while single-threaded; calling `set_var` once
    // Tokio worker threads exist is UB on Unix (races with libc `getenv` / child spawns).
    if !MULTITHREADED.load(Ordering::Acquire)
        && std::env::var_os("PATH").as_deref() != Some(joined.as_os_str())
    {
        std::env::set_var("PATH", joined);
    }
}

#[cfg(unix)]
fn apply_login_env(login: &[(String, String)]) {
    if login.is_empty() {
        return;
    }
    if let Ok(mut slot) = resolved_login_env_slot().write() {
        slot.clear();
        for (k, v) in login {
            if k != "PATH" && !SKIP_ENV.contains(&k.as_str()) {
                slot.insert(k.clone(), v.clone());
            }
        }
    }
    if !MULTITHREADED.load(Ordering::Acquire) {
        for (k, v) in login {
            if k != "PATH" && !SKIP_ENV.contains(&k.as_str()) && std::env::var_os(k).is_none() {
                std::env::set_var(k, v);
            }
        }
    }
}

#[cfg(any(unix, test))]
fn apply_refreshed_unix_login_path(
    cache_file: &Path,
    shell: &str,
    stamps: &[ShellRcStamp],
    login_path: Option<&str>,
) {
    if let Some(p) = login_path.filter(|p| is_safe_cached_path(p)) {
        write_shell_path_cache(cache_file, shell, stamps, p);
        if let Some(joined) = build_merged_path(Some(p)) {
            apply_resolved_path(joined);
        }
    } else if resolved_path_slot().read().ok().and_then(|g| g.clone()).is_none() {
        if let Some(joined) = build_merged_path(None) {
            apply_resolved_path(joined);
        }
    }
}

#[cfg(unix)]
fn refresh_unix_login_shell_and_cache() {
    let shell = default_unix_shell();
    let home = crate::paths::home();
    // Capture rc stamps before spawning the shell so edits made during the probe invalidate on next boot.
    let stamps = current_unix_rc_stamps(&home);
    let cache_file = shell_path_cache_file();
    let login = login_shell_env();
    apply_login_env(&login);
    let login_path = login
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty());
    apply_refreshed_unix_login_path(&cache_file, &shell, &stamps, login_path);
}

/// Fast single-threaded startup PATH initialization executed BEFORE Tokio starts and BEFORE IPC bind.
/// - On Unix: reads `~/.yi-console/shell-path.cache` keyed by `$SHELL` + shell rc file mtimes.
///   On a cache hit, merges and applies `PATH` in <0.5ms and marks `path_ready = true` so `which()`
///   never blocks on warm boots, while still returning `true` so `start_fix_path_background()` hydrates
///   non-`PATH` login-shell env vars into memory after IPC bind (never persisting secrets to disk).
///   On a cold/stale cache miss, merges inherited + common install directories immediately without
///   spawning a login shell and leaves `path_ready = false` until `start_fix_path_background()` finishes.
/// - On Windows: merges registry + common install directories synchronously and returns `false`.
pub fn init_path_fast() -> bool {
    #[cfg(unix)]
    {
        let shell = default_unix_shell();
        let home = crate::paths::home();
        let stamps = current_unix_rc_stamps(&home);
        let cache_file = shell_path_cache_file();
        if let Some(cached_path) = read_shell_path_cache(&cache_file, &shell, &stamps) {
            if let Some(joined) = build_merged_path(Some(&cached_path)) {
                apply_resolved_path(joined);
            }
            mark_bg_path_ready();
            return true;
        }
        if let Some(joined) = build_merged_path(None) {
            apply_resolved_path(joined);
        }
        true
    }
    #[cfg(not(unix))]
    {
        if let Some(joined) = build_merged_path(None) {
            apply_resolved_path(joined);
        }
        mark_bg_all_done();
        false
    }
}

/// Spawn a background OS thread to probe the user's login shell `PATH` and env vars, update thread-safe
/// in-process `PATH` / env slots, and persist `~/.yi-console/shell-path.cache` (`PATH` only).
/// Preserves `path_ready` when `init_path_fast()` already warmed `PATH` from cache so `which()` stays
/// non-blocking on warm boots while non-`PATH` env vars hydrate in the background.
/// Never calls `std::env::set_var` once `MULTITHREADED` is set.
pub fn start_fix_path_background() {
    let lock = &bg_path_sync().0;
    {
        let mut st = lock.lock().unwrap();
        if st.started && (!st.path_ready || !st.env_ready) {
            return;
        }
        st.started = true;
        st.env_ready = false;
    }
    #[cfg(unix)]
    {
        let spawned = std::thread::Builder::new()
            .name("fix-path".into())
            .spawn(move || {
                let _done = BgPathDoneGuard;
                {
                    let mut st = bg_path_sync().0.lock().unwrap();
                    st.bg_thread = Some(std::thread::current().id());
                }
                refresh_unix_login_shell_and_cache();
            });
        if spawned.is_err() {
            mark_bg_all_done();
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(joined) = build_merged_path(None) {
            apply_resolved_path(joined);
        }
        mark_bg_all_done();
    }
}

/// Wait until any in-flight cold `PATH` probe completes (bounded by a 6s safety cap).
/// Returns immediately on warm boots where `shell-path.cache` already populated `PATH`, or when no probe is running.
pub fn ensure_path_fixed() {
    let (lock, cvar) = bg_path_sync();
    let me = std::thread::current().id();
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    let mut st = lock.lock().unwrap();
    while st.started && !st.path_ready && st.bg_thread != Some(me) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (guard, res) = cvar.wait_timeout(st, remaining).unwrap();
        st = guard;
        if res.timed_out() {
            break;
        }
    }
}

/// Wait until any in-flight background login-shell `PATH` + env hydration finishes (bounded by a 6s safety cap).
/// Returns immediately if no background hydration is running.
pub fn ensure_env_fixed() {
    let (lock, cvar) = bg_path_sync();
    let me = std::thread::current().id();
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    let mut st = lock.lock().unwrap();
    while st.started && (!st.path_ready || !st.env_ready) && st.bg_thread != Some(me) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (guard, res) = cvar.wait_timeout(st, remaining).unwrap();
        st = guard;
        if res.timed_out() {
            break;
        }
    }
}

/// Return the effective daemon `PATH` (including any off-thread login-shell or registry refresh
/// stored without mutating `std::env`), waiting for any in-flight cold `PATH` probe first.
pub fn effective_path() -> Option<OsString> {
    if is_bg_path_running() {
        ensure_path_fixed();
    }
    if let Ok(slot) = resolved_path_slot().read() {
        if let Some(ref p) = *slot {
            return Some(p.clone());
        }
    }
    std::env::var_os("PATH")
}

/// Snapshot thread-safe default environment entries (`PATH` from `resolved_path_slot()` plus, on Unix,
/// hydrated login-shell variables absent from `std::env`) for child process builders (`portable_pty`, `tmux`, `Command`).
/// Waits for any in-flight background login-shell hydration so spawned children inherit fresh values
/// without mutating process `std::env`. Apply BEFORE caller `env_unset` / `env_set` overrides.
pub fn effective_env_defaults() -> Vec<(OsString, OsString)> {
    if is_bg_env_running() || is_bg_path_running() {
        ensure_env_fixed();
    }
    let mut out = Vec::new();
    #[cfg(unix)]
    {
        if let Ok(guard) = resolved_login_env_slot().read() {
            for (k, v) in guard.iter() {
                if std::env::var_os(k).is_none() {
                    out.push((OsString::from(k), OsString::from(v)));
                }
            }
        }
    }
    if let Ok(slot) = resolved_path_slot().read() {
        if let Some(ref p) = *slot {
            out.push((OsString::from("PATH"), p.clone()));
        }
    }
    out
}

/// Apply resolved `PATH` and (on Unix) hydrated login-shell defaults to `cmd` without mutating
/// process `std::env`. Call before applying caller-specific `env_remove` / `env` overrides.
pub fn apply_effective_env(cmd: &mut std::process::Command) {
    for (k, v) in effective_env_defaults() {
        cmd.env(k, v);
    }
}

/// Apply resolved `PATH` and (on Unix) hydrated login-shell defaults to a `tokio::process::Command`
/// without mutating process `std::env`. Call before applying caller-specific `env_remove` / `env` overrides.
pub fn apply_effective_env_tokio(cmd: &mut tokio::process::Command) {
    for (k, v) in effective_env_defaults() {
        cmd.env(k, v);
    }
}

/// Processes started by systemd / launchd have a short PATH without directories like nvm or ~/.local/bin,
/// and don't get API keys exported in rc files either.
/// Fetch the live environment from a login shell, update in-memory slots and `~/.yi-console/shell-path.cache`,
/// and merge common install directories.
/// On Windows, merge the current user and system PATH from the registry instead, since the daemon's inherited PATH
/// predates any installer that ran after it started.
/// Runs on CLI install and explicitly on tool detection / updates so newly installed tools or rc edits are picked up live.
pub fn fix_path() {
    ensure_env_fixed();
    #[cfg(unix)]
    {
        refresh_unix_login_shell_and_cache();
    }
    #[cfg(not(unix))]
    {
        if let Some(joined) = build_merged_path(None) {
            apply_resolved_path(joined);
        }
    }
}

fn push_unique(v: &mut Vec<PathBuf>, p: PathBuf) {
    // Windows paths are case-insensitive, and PATH entries often differ only by a trailing backslash
    let key = |p: &Path| {
        let s = p.to_string_lossy();
        let s = s.trim_end_matches(['\\', '/']);
        if cfg!(windows) { s.to_lowercase() } else { s.to_string() }
    };
    if p.as_os_str().is_empty() {
        return;
    }
    let k = key(&p);
    if !v.iter().any(|x| key(x) == k) {
        v.push(p);
    }
}

/// System PATH followed by user PATH from the registry (the order Windows uses for new processes), with %VARS% expanded
#[cfg(windows)]
fn registry_env_var(name: &str) -> Vec<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    fn read(root: HKEY, sub: &str, name: &str) -> Option<String> {
        const ERROR_MORE_DATA: u32 = 234;
        let (sub, name) = (wide(sub), wide(name));
        let mut buf = vec![0u16; 4096];
        loop {
            let mut len = (buf.len() * 2) as u32;
            // Without RRF_NOEXPAND, REG_EXPAND_SZ values are expanded and returned as REG_SZ
            let r = unsafe {
                RegGetValueW(root, sub.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len)
            };
            match r {
                0 => {
                    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    return Some(String::from_utf16_lossy(&buf[..n]));
                }
                ERROR_MORE_DATA if buf.len() < 1 << 20 => buf.resize(buf.len() * 4, 0),
                _ => return None,
            }
        }
    }
    [
        read(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment", name),
        read(HKEY_CURRENT_USER, "Environment", name),
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(windows)]
fn registry_path() -> Vec<PathBuf> {
    registry_env_var("Path")
        .into_iter()
        .flat_map(|s| s.split(';').map(str::trim).filter(|x| !x.is_empty()).map(PathBuf::from).collect::<Vec<_>>())
        .collect()
}

/// Read an environment variable from the daemon process, falling back on Windows to user/system registry
/// environment variables (user wins over system) when set after the daemon started.
pub fn host_env_var(name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(name) {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    #[cfg(unix)]
    {
        if is_bg_env_running() {
            ensure_env_fixed();
        }
        if let Ok(guard) = resolved_login_env_slot().read() {
            if let Some(v) = guard.get(name) {
                let t = v.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    #[cfg(windows)]
    {
        // registry_env_var returns [HKLM, HKCU]; user scope wins for non-PATH variables
        if let Some(v) = registry_env_var(name)
            .into_iter()
            .rev()
            .map(|s| s.trim().to_string())
            .find(|s| !s.is_empty())
        {
            return Some(v);
        }
    }
    None
}

/// Variables that belong only to that shell process and shouldn't be carried into the daemon
#[cfg(unix)]
const SKIP_ENV: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "PS1", "PS2", "TERM", "COLUMNS", "LINES", "SHELLOPTS", "BASHOPTS"];

/// Partition Unix PATH entries so bare OS system dirs (`/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`)
/// move behind user login shell and Homebrew dirs, while preserving any custom inherited prefixes.
#[cfg(any(unix, test))]
fn split_unix_system_paths(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut front = Vec::with_capacity(paths.len());
    let mut sys = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches('/');
        if matches!(trimmed, "/usr/bin" | "/bin" | "/usr/sbin" | "/sbin") {
            sys.push(p);
        } else {
            front.push(p);
        }
    }
    (front, sys)
}

#[cfg(unix)]
fn login_shell_env() -> Vec<(String, String)> {
    let shell = default_unix_shell();
    // Separate `-l -i -c` flags work across bash, zsh, and fish.
    // Use POSIX `awk` with `printf "%c", 0` instead of GNU-only `env -0` (macOS BSD `/usr/bin/env` rejects `-0`).
    let script = "printf '__AH__'; awk 'BEGIN{for(k in ENVIRON) printf \"%s=%s%c\", k, ENVIRON[k], 0}'; printf '__AH__'";
    let Some(out) = run_with_timeout(
        std::process::Command::new(&shell)
            .args(["-l", "-i", "-c", script])
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(5),
    ) else {
        return vec![];
    };
    parse_env_block(&String::from_utf8_lossy(&out))
}

#[cfg(unix)]
fn default_unix_shell() -> String {
    if let Ok(sh) = std::env::var("SHELL") {
        if !sh.trim().is_empty() {
            return sh;
        }
    }
    if cfg!(target_os = "macos") {
        "/bin/zsh".into()
    } else {
        "/bin/bash".into()
    }
}

#[cfg(any(unix, test))]
fn parse_env_block(s: &str) -> Vec<(String, String)> {
    let Some(start) = s.find("__AH__").map(|i| i + 6) else {
        return vec![];
    };
    let Some(end) = s[start..].rfind("__AH__").map(|i| i + start) else {
        return vec![];
    };
    let body = &s[start..end];
    if body.contains('\0') {
        body.split('\0')
            .filter_map(|kv| kv.split_once('='))
            .filter(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    } else {
        body.lines()
            .filter_map(|kv| kv.split_once('='))
            .filter(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }
}

pub(crate) fn run_with_timeout(cmd: &mut std::process::Command, t: Duration) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::sync::mpsc;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Place child in its own process group so timeouts reap grandchildren (e.g. npm wrappers
        // spawning native CLI binaries) that would otherwise keep the inherited stdout pipe open.
        // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }

    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    #[cfg(unix)]
    let pid = child.id();
    // Drain stdout concurrently so chatty shell rc files (>64 KiB) never deadlock on the OS pipe buffer
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });

    let kill_group = |child: &mut std::process::Child| {
        #[cfg(unix)]
        {
            if let Ok(pgid) = libc::pid_t::try_from(pid) {
                if pgid > 1 {
                    // SAFETY: Sending SIGKILL to the child's dedicated process group reaps orphaned grandchildren.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    let start = std::time::Instant::now();
    let mut poll_ms = 2u64;
    let mut received_buf: Option<Vec<u8>> = None;
    let mut reader_closed = false;

    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Err(_) => {
                kill_group(&mut child);
                return None;
            }
            Ok(None) => {}
        }
        let remaining = t.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            kill_group(&mut child);
            return None;
        }
        let slice = Duration::from_millis(poll_ms).min(remaining);
        if received_buf.is_none() && !reader_closed {
            match rx.recv_timeout(slice) {
                Ok(buf) => {
                    // Stdout hit EOF: wake immediately instead of sleeping for a fixed poll interval.
                    received_buf = Some(buf);
                    poll_ms = 1;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    reader_closed = true;
                    poll_ms = 1;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        } else {
            std::thread::sleep(slice);
        }
        poll_ms = (poll_ms * 2).min(25);
    }

    if let Some(buf) = received_buf {
        return Some(buf);
    }

    // Child exited: wait briefly for EOF on stdout; if an escaped grandchild still holds the pipe,
    // kill the process group so we never block indefinitely.
    match rx.recv_timeout(Duration::from_millis(500)) {
        Ok(buf) => Some(buf),
        Err(_) => {
            kill_group(&mut child);
            rx.recv_timeout(Duration::from_millis(500)).ok()
        }
    }
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return meta.permissions().mode() & 0o111 != 0;
    }
    #[cfg(not(unix))]
    true
}

fn path_dedup_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s.into_owned()
    }
}

fn find_in_path_dirs(
    name: &str,
    dirs: &[PathBuf],
    pathext: Option<&str>,
    stop_after_first: bool,
) -> Vec<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        return if is_executable_file(p) {
            vec![p.to_path_buf()]
        } else {
            vec![]
        };
    }
    let exts: Vec<String> = if cfg!(windows) {
        let mut list: Vec<String> = pathext
            .unwrap_or(".EXE;.CMD;.BAT;.COM")
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .collect();
        // Only allow a bare match on Windows when the caller already passed an explicit extension;
        // otherwise npm/pnpm/yarn extensionless POSIX shell shims (e.g. `agent` beside `agent.cmd`)
        // would falsely match and fail CreateProcess with ERROR_BAD_EXE_FORMAT.
        if p.extension().is_some() {
            list.insert(0, String::new());
        }
        list
    } else {
        vec![String::new()]
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        for ext in &exts {
            let cand = dir.join(format!("{name}{ext}"));
            if is_executable_file(&cand) && seen.insert(path_dedup_key(&cand)) {
                out.push(cand);
                if stop_after_first {
                    return out;
                }
            }
        }
    }
    out
}

fn find_on_path(name: &str, stop_after_first: bool) -> Vec<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        return if is_executable_file(p) {
            vec![p.to_path_buf()]
        } else {
            vec![]
        };
    }
    // On a cold start with background PATH probing in flight, wait BEFORE searching so login-shell
    // directories retain precedence over fallback common/system directories.
    if is_bg_path_running() {
        ensure_path_fixed();
    }
    let Some(path) = effective_path() else {
        return vec![];
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let pathext = cfg!(windows).then(|| std::env::var("PATHEXT").ok()).flatten();
    find_in_path_dirs(name, &dirs, pathext.as_deref(), stop_after_first)
}

/// Find all matching executables on PATH in search order.
pub fn which_all(name: &str) -> Vec<PathBuf> {
    find_on_path(name, false)
}

/// Find an executable on PATH (short-circuits on the first match).
pub fn which(name: &str) -> Option<PathBuf> {
    find_on_path(name, true).into_iter().next()
}

/// Resolve a built-in AI agent's executable: settings override (`agents` / `tools`) first, then `binary_names` on PATH.
pub fn resolve_agent_binary(
    agent_id: &str,
    binary_names: &[&str],
    settings: &DaemonSettings,
) -> Option<PathBuf> {
    if let Some(o) = settings.effective_agent_override(agent_id) {
        if !o.command.is_empty() {
            return which(&o.command).or_else(|| Some(PathBuf::from(&o.command)));
        }
    }
    binary_names.iter().find_map(|n| which(n))
}

/// Resolve the executable path for a non-AI session kind (`Shell`, `Files`, `Browser`).
pub fn resolve_non_ai_program(kind: &SessionKind, settings: &DaemonSettings) -> Option<PathBuf> {
    match kind {
        SessionKind::Shell => {
            if let Some(o) = settings.effective_agent_override("shell") {
                if !o.command.is_empty() {
                    return which(&o.command).or_else(|| Some(PathBuf::from(&o.command)));
                }
            }
            Some(PathBuf::from(default_shell()))
        }
        // Files and Browser sessions have no CLI executable; return a placeholder so they appear available.
        SessionKind::Files | SessionKind::Browser => Some(PathBuf::new()),
        SessionKind::Agent(_) => None,
    }
}

pub fn default_shell() -> String {
    if cfg!(windows) {
        if which("pwsh").is_some() {
            "pwsh".into()
        } else {
            "powershell".into()
        }
    } else {
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if cfg!(target_os = "macos") {
                    "/bin/zsh".into()
                } else {
                    "/bin/bash".into()
                }
            })
    }
}

pub fn extra_args_for_agent(agent_id: &str, settings: &DaemonSettings) -> Vec<String> {
    settings
        .effective_agent_override(agent_id)
        .map(|o| o.extra_args.clone())
        .unwrap_or_default()
}

const TOOL_VERSION_CACHE_VERSION: u32 = 1;
const MAX_TOOL_VERSION_CACHE_FILE_BYTES: u64 = 64 * 1024;
const MAX_TOOL_VERSION_CACHE_ENTRIES: usize = 64;
const MAX_CACHED_VERSION_LEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ToolVersionCacheEntry {
    #[serde(default)]
    target: String,
    mtime_secs: i64,
    mtime_nanos: u32,
    size: u64,
    version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ToolVersionCache {
    version: u32,
    entries: BTreeMap<String, ToolVersionCacheEntry>,
}

fn tool_version_cache_file() -> PathBuf {
    crate::paths::base_dir().join("tool-versions.cache")
}

#[derive(Default)]
struct ToolVersionCacheState {
    generation: u64,
    loaded_path: Option<PathBuf>,
    entries: BTreeMap<String, ToolVersionCacheEntry>,
}

fn tool_version_cache_slot() -> &'static Mutex<ToolVersionCacheState> {
    static SLOT: OnceLock<Mutex<ToolVersionCacheState>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(ToolVersionCacheState::default()))
}

fn ensure_tool_version_cache_loaded<'a>(
    state: &'a mut ToolVersionCacheState,
    cache_file: &Path,
) -> &'a mut BTreeMap<String, ToolVersionCacheEntry> {
    if state.loaded_path.as_deref() != Some(cache_file) {
        state.entries = read_tool_version_cache_file(cache_file);
        state.loaded_path = Some(cache_file.to_path_buf());
    }
    &mut state.entries
}

fn is_safe_cached_version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CACHED_VERSION_LEN
        && !s.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r'))
}

fn tool_version_stamp(p: &Path) -> Option<(String, String, i64, u32, u64)> {
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() {
        return None;
    }
    let (mtime_secs, mtime_nanos) = match meta.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                (-(d.as_secs() as i64), d.subsec_nanos())
            }
        },
        Err(_) => return None,
    };
    let key = p.to_string_lossy().into_owned();
    let target = std::fs::canonicalize(p)
        .ok()
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some((key, target, mtime_secs, mtime_nanos, meta.len()))
}

fn read_tool_version_cache_file(cache_file: &Path) -> BTreeMap<String, ToolVersionCacheEntry> {
    let Ok(meta) = std::fs::symlink_metadata(cache_file) else {
        return BTreeMap::new();
    };
    if meta.file_type().is_symlink()
        || !meta.is_file()
        || meta.len() > MAX_TOOL_VERSION_CACHE_FILE_BYTES
    {
        return BTreeMap::new();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return BTreeMap::new();
        }
    }
    let Ok(raw) = std::fs::read(cache_file) else {
        return BTreeMap::new();
    };
    let Ok(parsed) = serde_json::from_slice::<ToolVersionCache>(&raw) else {
        return BTreeMap::new();
    };
    if parsed.version != TOOL_VERSION_CACHE_VERSION {
        return BTreeMap::new();
    }
    parsed
        .entries
        .into_iter()
        .filter(|(k, v)| !k.is_empty() && is_safe_cached_version(&v.version))
        .take(MAX_TOOL_VERSION_CACHE_ENTRIES)
        .collect()
}

fn write_tool_version_cache_file(
    cache_file: &Path,
    entries: &BTreeMap<String, ToolVersionCacheEntry>,
) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = cache_file.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let payload = ToolVersionCache {
        version: TOOL_VERSION_CACHE_VERSION,
        entries: entries.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    if bytes.len() as u64 > MAX_TOOL_VERSION_CACHE_FILE_BYTES {
        return;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".tool-versions.cache.tmp.{}.{}",
        std::process::id(),
        seq
    ));
    let write_ok = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.flush()?;
        Ok(())
    })();
    if write_ok.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, cache_file).is_err() {
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(cache_file);
            if std::fs::rename(&tmp, cache_file).is_ok() {
                return;
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

fn lookup_cached_tool_version_in(
    slot: &Mutex<ToolVersionCacheState>,
    cache_file: &Path,
    p: &Path,
) -> (Option<String>, u64) {
    let stamp = tool_version_stamp(p);
    let mut state = slot.lock().unwrap();
    let gen = state.generation;
    let Some((key, target, mtime_secs, mtime_nanos, size)) = stamp else {
        return (None, gen);
    };
    let entries = ensure_tool_version_cache_loaded(&mut state, cache_file);
    let hit = entries.get(&key).and_then(|entry| {
        if entry.target == target
            && entry.mtime_secs == mtime_secs
            && entry.mtime_nanos == mtime_nanos
            && entry.size == size
            && is_safe_cached_version(&entry.version)
        {
            Some(entry.version.clone())
        } else {
            None
        }
    });
    (hit, gen)
}

fn lookup_cached_tool_version(cache_file: &Path, p: &Path) -> (Option<String>, u64) {
    lookup_cached_tool_version_in(tool_version_cache_slot(), cache_file, p)
}

fn store_cached_tool_version_in(
    slot: &Mutex<ToolVersionCacheState>,
    cache_file: &Path,
    p: &Path,
    version: &str,
    expected_gen: u64,
) {
    if !is_safe_cached_version(version) {
        return;
    }
    let Some((key, target, mtime_secs, mtime_nanos, size)) = tool_version_stamp(p) else {
        return;
    };
    // Serialize in-memory mutation and disk persistence under the same mutex and fence by
    // `generation` so concurrent worker probes never overwrite newer snapshots, race
    // `remove_file + rename` on Windows, or resurrect stale versions after invalidation.
    let mut state = slot.lock().unwrap();
    if state.generation != expected_gen {
        return;
    }
    let entries = ensure_tool_version_cache_loaded(&mut state, cache_file);
    entries.insert(
        key,
        ToolVersionCacheEntry {
            target,
            mtime_secs,
            mtime_nanos,
            size,
            version: version.to_string(),
        },
    );
    while entries.len() > MAX_TOOL_VERSION_CACHE_ENTRIES {
        if let Some(first_key) = entries.keys().next().cloned() {
            entries.remove(&first_key);
        } else {
            break;
        }
    }
    write_tool_version_cache_file(cache_file, entries);
}

fn store_cached_tool_version(cache_file: &Path, p: &Path, version: &str, expected_gen: u64) {
    store_cached_tool_version_in(tool_version_cache_slot(), cache_file, p, version, expected_gen);
}

fn invalidate_tool_version_cache_in(slot: &Mutex<ToolVersionCacheState>, cache_file: &Path) {
    let mut state = slot.lock().unwrap();
    state.generation = state.generation.wrapping_add(1);
    state.loaded_path = Some(cache_file.to_path_buf());
    state.entries.clear();
    let _ = std::fs::remove_file(cache_file);
}

fn invalidate_tool_version_cache_at(cache_file: &Path) {
    invalidate_tool_version_cache_in(tool_version_cache_slot(), cache_file);
}

/// Drop cached CLI `--version` metadata so explicit detection refreshes (e.g. after CLI upgrades
/// where wrapper shims keep identical mtime/size) re-probe live executables.
pub(crate) fn invalidate_tool_version_cache() {
    let cache_file = tool_version_cache_file();
    invalidate_tool_version_cache_at(&cache_file);
}

pub(crate) fn version_of(p: &Path) -> Option<String> {
    let cache_file = tool_version_cache_file();
    let (cached, start_gen) = lookup_cached_tool_version(&cache_file, p);
    if let Some(ver) = cached {
        return Some(ver);
    }
    let probed = version_of_timeout(p, Duration::from_secs(8))?;
    store_cached_tool_version(&cache_file, p, &probed, start_gen);
    Some(probed)
}

pub fn version_of_timeout(p: &Path, timeout: Duration) -> Option<String> {
    let mut cmd = crate::adapters::std_command(p, &["--version".to_string()]);
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = run_with_timeout(&mut cmd, timeout)?;
    let s = String::from_utf8_lossy(&out);
    s.lines().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn env_block_ignores_rc_noise() {
        let s = "welcome!\n__AH__A=1\0KEY=x=y\0MULTI=a\nb\0__AH__";
        let v = parse_env_block(s);
        assert_eq!(
            v,
            vec![("A".into(), "1".into()), ("KEY".into(), "x=y".into()), ("MULTI".into(), "a\nb".into())]
        );
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn env_block_supports_nul_and_newline_fallback() {
        let nul = "welcome!\n__AH__A=1\0KEY=x=y\0MULTI=a\nb\0__AH__";
        assert_eq!(
            parse_env_block(nul),
            vec![
                ("A".into(), "1".into()),
                ("KEY".into(), "x=y".into()),
                ("MULTI".into(), "a\nb".into()),
            ]
        );
        let nl = "banner\n__AH__FOO=bar\nPATH=/opt/homebrew/bin:/usr/bin\n__AH__";
        assert_eq!(
            parse_env_block(nl),
            vec![
                ("FOO".into(), "bar".into()),
                ("PATH".into(), "/opt/homebrew/bin:/usr/bin".into()),
            ]
        );
    }

    #[test]
    fn split_unix_system_paths_defers_usr_bin_behind_custom_and_homebrew() {
        let (front, sys) = split_unix_system_paths(vec![
            PathBuf::from("/tmp/custom-bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/sbin"),
            PathBuf::from("/sbin"),
        ]);
        assert_eq!(
            front,
            vec![PathBuf::from("/tmp/custom-bin"), PathBuf::from("/opt/homebrew/bin")]
        );
        assert_eq!(
            sys,
            vec![
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
                PathBuf::from("/usr/sbin"),
                PathBuf::from("/sbin"),
            ]
        );
    }

    #[test]
    fn push_unique_ignores_trailing_slash() {
        let mut v = vec![PathBuf::from("/a/bin")];
        push_unique(&mut v, PathBuf::from("/a/bin/"));
        push_unique(&mut v, PathBuf::new());
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn shell_path_cache_hits_and_invalidates_on_rc_change_or_shell_change() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let etc_dir = tmp.path().join("etc");
        let paths_d = etc_dir.join("paths.d");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&paths_d).unwrap();
        let zshrc = home.join(".zshrc");
        let etc_paths = etc_dir.join("paths");
        let extra_path_file = paths_d.join("10-local");
        std::fs::write(&zshrc, "export PATH=\"/opt/custom/bin:$PATH\"\n").unwrap();
        std::fs::write(&etc_paths, "/usr/local/bin\n").unwrap();
        std::fs::write(&extra_path_file, "/opt/extra/bin\n").unwrap();

        let cache_file = tmp.path().join("shell-path.cache");
        let stamps1 = collect_rc_stamps(&home, &[etc_paths.as_path(), paths_d.as_path()]);
        assert_eq!(read_shell_path_cache(&cache_file, "/bin/zsh", &stamps1), None);

        write_shell_path_cache(&cache_file, "/bin/zsh", &stamps1, "/opt/custom/bin:/usr/bin");
        assert_eq!(
            read_shell_path_cache(&cache_file, "/bin/zsh", &stamps1).as_deref(),
            Some("/opt/custom/bin:/usr/bin")
        );
        // Changing SHELL invalidates the cache.
        assert_eq!(read_shell_path_cache(&cache_file, "/bin/bash", &stamps1), None);

        // Editing ~/.zshrc changes size/mtime and invalidates the cache.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(
            &zshrc,
            "export PATH=\"/opt/custom/bin:/opt/nvm/bin:$PATH\"\n",
        )
        .unwrap();
        let stamps2 = collect_rc_stamps(&home, &[etc_paths.as_path(), paths_d.as_path()]);
        assert_ne!(stamps1, stamps2);
        assert_eq!(read_shell_path_cache(&cache_file, "/bin/zsh", &stamps2), None);

        // Updating cache with the new stamps restores the cache hit.
        write_shell_path_cache(
            &cache_file,
            "/bin/zsh",
            &stamps2,
            "/opt/custom/bin:/opt/nvm/bin:/usr/bin",
        );
        assert_eq!(
            read_shell_path_cache(&cache_file, "/bin/zsh", &stamps2).as_deref(),
            Some("/opt/custom/bin:/opt/nvm/bin:/usr/bin")
        );

        // Adding a new file under paths.d invalidates the cache.
        std::fs::write(paths_d.join("20-more"), "/opt/more/bin\n").unwrap();
        let stamps3 = collect_rc_stamps(&home, &[etc_paths.as_path(), paths_d.as_path()]);
        assert_ne!(stamps2, stamps3);
        assert_eq!(read_shell_path_cache(&cache_file, "/bin/zsh", &stamps3), None);

        // Corrupt JSON in cache degrades cleanly to cache miss.
        std::fs::write(&cache_file, b"{not valid json").unwrap();
        assert_eq!(read_shell_path_cache(&cache_file, "/bin/zsh", &stamps3), None);
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_wakes_on_eof_and_returns_stdout() {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "printf 'hello-fast'"])
            .stdin(std::process::Stdio::null());
        let out = run_with_timeout(&mut cmd, Duration::from_secs(2));
        assert_eq!(out.as_deref(), Some(b"hello-fast".as_slice()));
    }

    fn slot_test_guard() -> SlotTestGuard {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let guard = LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_mt = MULTITHREADED.load(Ordering::SeqCst);
        let prev_path = resolved_path_slot().read().unwrap().clone();
        #[cfg(unix)]
        let prev_env = resolved_login_env_slot().read().unwrap().clone();
        let prev_bg = {
            let st = bg_path_sync().0.lock().unwrap();
            (st.started, st.path_ready, st.env_ready, st.bg_thread)
        };
        SlotTestGuard {
            _lock: guard,
            prev_mt,
            prev_path,
            #[cfg(unix)]
            prev_env,
            prev_bg,
        }
    }

    struct SlotTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev_mt: bool,
        prev_path: Option<OsString>,
        #[cfg(unix)]
        prev_env: HashMap<String, String>,
        prev_bg: (bool, bool, bool, Option<std::thread::ThreadId>),
    }

    impl Drop for SlotTestGuard {
        fn drop(&mut self) {
            MULTITHREADED.store(self.prev_mt, Ordering::SeqCst);
            *resolved_path_slot().write().unwrap() = self.prev_path.take();
            #[cfg(unix)]
            {
                *resolved_login_env_slot().write().unwrap() = std::mem::take(&mut self.prev_env);
            }
            let (lock, cvar) = bg_path_sync();
            let mut st = lock.lock().unwrap();
            st.started = self.prev_bg.0;
            st.path_ready = self.prev_bg.1;
            st.env_ready = self.prev_bg.2;
            st.bg_thread = self.prev_bg.3;
            cvar.notify_all();
        }
    }

    #[test]
    fn multithreaded_resolved_path_and_login_env_propagate_to_child_without_mutating_process_env() {
        let _g = slot_test_guard();
        let tmp = tempfile::tempdir().unwrap();
        let extra_bin = tmp.path().join("extra-bin");
        std::fs::create_dir_all(&extra_bin).unwrap();

        let orig_env_path = std::env::var_os("PATH");
        let mut combined = vec![extra_bin.clone()];
        if let Some(ref p) = orig_env_path {
            combined.extend(std::env::split_paths(p));
        }
        let updated_path = std::env::join_paths(combined).unwrap();

        mark_multithreaded();
        apply_resolved_path(updated_path.clone());
        assert_eq!(
            std::env::var_os("PATH"),
            orig_env_path,
            "multithreaded PATH updates must never mutate process std::env"
        );
        assert_eq!(effective_path().as_ref(), Some(&updated_path));

        #[cfg(unix)]
        {
            apply_login_env(&[
                ("YI_W6C_HYDRATED_A".into(), "alpha".into()),
                ("YI_W6C_HYDRATED_B".into(), "beta".into()),
                ("PATH".into(), "/should/not/enter/login/env".into()),
            ]);
            assert!(
                std::env::var_os("YI_W6C_HYDRATED_A").is_none(),
                "multithreaded login env updates must never mutate process std::env"
            );
            assert_eq!(host_env_var("YI_W6C_HYDRATED_A").as_deref(), Some("alpha"));
            assert_eq!(host_env_var("YI_W6C_HYDRATED_B").as_deref(), Some("beta"));

            // Child spawned via adapters::std_command receives updated PATH and hydrated login env.
            let out = crate::adapters::std_command(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "printf '%s|%s|%s' \"$PATH\" \"$YI_W6C_HYDRATED_A\" \"$YI_W6C_HYDRATED_B\""
                        .into(),
                ],
            )
            .output()
            .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut parts = stdout.split('|');
            let child_path = parts.next().unwrap_or("");
            assert!(
                child_path.contains(&extra_bin.to_string_lossy().into_owned()),
                "child PATH must include resolved_path_slot entry: {child_path}"
            );
            assert_eq!(parts.next(), Some("alpha"));
            assert_eq!(parts.next(), Some("beta"));

            // Caller env_remove / env overrides applied after std_command must win over hydrated defaults.
            let mut isolated = crate::adapters::std_command(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "printf '%s|%s' \"${YI_W6C_HYDRATED_A:-unset}\" \"$YI_W6C_HYDRATED_B\"".into(),
                ],
            );
            isolated.env_remove("YI_W6C_HYDRATED_A");
            isolated.env("YI_W6C_HYDRATED_B", "override");
            let iso_out = isolated.output().unwrap();
            assert_eq!(String::from_utf8_lossy(&iso_out.stdout), "unset|override");

            // Subsequent successful refresh clears removed rc keys, while an empty/failed probe keeps existing ones.
            apply_login_env(&[("YI_W6C_HYDRATED_A".into(), "alpha2".into())]);
            assert_eq!(host_env_var("YI_W6C_HYDRATED_A").as_deref(), Some("alpha2"));
            assert_eq!(host_env_var("YI_W6C_HYDRATED_B"), None);
            apply_login_env(&[]);
            assert_eq!(host_env_var("YI_W6C_HYDRATED_A").as_deref(), Some("alpha2"));
        }

        #[cfg(windows)]
        {
            let out = crate::adapters::std_command(
                Path::new("cmd"),
                &["/c".into(), "set".into(), "PATH".into()],
            )
            .output()
            .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout
                    .to_ascii_lowercase()
                    .contains(&extra_bin.to_string_lossy().to_ascii_lowercase()),
                "child PATH must include resolved_path_slot entry: {stdout}"
            );
        }
    }

    #[test]
    fn warm_path_ready_keeps_which_nonblocking_while_env_hydration_completes() {
        let _g = slot_test_guard();
        {
            let mut st = bg_path_sync().0.lock().unwrap();
            st.started = true;
            st.path_ready = true;
            st.env_ready = false;
            st.bg_thread = None;
        }
        // Warm cache hit keeps path_ready = true so PATH lookups do not wait on background env hydration.
        assert!(!is_bg_path_running());
        assert!(is_bg_env_running());

        let bg = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(25));
            #[cfg(unix)]
            {
                resolved_login_env_slot()
                    .write()
                    .unwrap()
                    .insert("YI_W6C_WARM_HYDRATED".into(), "from-bg".into());
            }
            mark_bg_all_done();
        });

        #[cfg(unix)]
        assert_eq!(
            host_env_var("YI_W6C_WARM_HYDRATED").as_deref(),
            Some("from-bg"),
            "host_env_var must wait for in-flight warm background env hydration on std::env miss"
        );
        #[cfg(not(unix))]
        ensure_env_fixed();

        bg.join().unwrap();
        assert!(!is_bg_env_running());
    }

    #[test]
    fn cold_find_on_path_waits_for_bg_path_to_preserve_login_shell_precedence() {
        let _g = slot_test_guard();
        let tmp = tempfile::tempdir().unwrap();
        let login_bin = tmp.path().join("login-bin");
        let fallback_bin = tmp.path().join("fallback-bin");
        std::fs::create_dir_all(&login_bin).unwrap();
        std::fs::create_dir_all(&fallback_bin).unwrap();

        let (bin_name, file_name) = if cfg!(windows) {
            ("yi_w6c_prec_tool", "yi_w6c_prec_tool.cmd")
        } else {
            ("yi_w6c_prec_tool", "yi_w6c_prec_tool")
        };
        let login_tool = login_bin.join(file_name);
        let fallback_tool = fallback_bin.join(file_name);
        std::fs::write(&login_tool, "#!/bin/sh\necho login\n").unwrap();
        std::fs::write(&fallback_tool, "#!/bin/sh\necho fallback\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&login_tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&fallback_tool, std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let orig_path = std::env::var_os("PATH");
        let mut fallback_entries = vec![fallback_bin.clone()];
        let mut login_entries = vec![login_bin.clone(), fallback_bin.clone()];
        if let Some(ref p) = orig_path {
            let split: Vec<PathBuf> = std::env::split_paths(p).collect();
            fallback_entries.extend(split.iter().cloned());
            login_entries.extend(split);
        }
        *resolved_path_slot().write().unwrap() = Some(std::env::join_paths(fallback_entries).unwrap());
        {
            let mut st = bg_path_sync().0.lock().unwrap();
            st.started = true;
            st.path_ready = false;
            st.env_ready = false;
            st.bg_thread = None;
        }

        let login_joined = std::env::join_paths(login_entries).unwrap();
        let bg = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            *resolved_path_slot().write().unwrap() = Some(login_joined);
            mark_bg_all_done();
        });

        let found = which(bin_name);
        bg.join().unwrap();
        assert_eq!(
            found.as_ref(),
            Some(&login_tool),
            "cold find_on_path must wait for background PATH probe so login-shell entries take precedence"
        );
    }

    #[test]
    fn failed_login_shell_refresh_preserves_warm_path_slot_and_populates_empty_slot() {
        let _g = slot_test_guard();
        mark_multithreaded();

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let warm_bin = tmp.path().join("warm-bin");
        let fresh_bin = tmp.path().join("fresh-bin");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&warm_bin).unwrap();
        std::fs::create_dir_all(&fresh_bin).unwrap();
        let cache_file = tmp.path().join("shell-path.cache");
        let stamps = collect_rc_stamps(&home, &[]);

        // 1. When resolved_path_slot() is empty, a failed/empty probe still populates fallback merged PATH.
        *resolved_path_slot().write().unwrap() = None;
        apply_refreshed_unix_login_path(&cache_file, "/bin/zsh", &stamps, None);
        assert!(
            resolved_path_slot().read().unwrap().is_some(),
            "empty resolved_path_slot must be populated with fallback merged PATH on failed probe"
        );
        assert!(
            !cache_file.exists(),
            "failed probe must not write shell-path.cache"
        );

        // 2. When resolved_path_slot() already holds a warm/resolved PATH, a failed probe must NOT clobber it.
        let mut warm_entries = vec![warm_bin.clone()];
        if let Some(p) = std::env::var_os("PATH") {
            warm_entries.extend(std::env::split_paths(&p));
        }
        let warm_joined = std::env::join_paths(warm_entries).unwrap();
        *resolved_path_slot().write().unwrap() = Some(warm_joined.clone());
        apply_refreshed_unix_login_path(&cache_file, "/bin/zsh", &stamps, None);
        assert_eq!(
            resolved_path_slot().read().unwrap().as_ref(),
            Some(&warm_joined),
            "failed login-shell probe must preserve an already-warm resolved_path_slot"
        );
        assert!(
            !cache_file.exists(),
            "failed probe must not overwrite shell-path.cache"
        );

        // 3. A subsequent successful login-shell PATH updates the cache and resolved_path_slot.
        let fresh_str = fresh_bin.to_string_lossy().into_owned();
        apply_refreshed_unix_login_path(&cache_file, "/bin/zsh", &stamps, Some(&fresh_str));
        assert_eq!(
            read_shell_path_cache(&cache_file, "/bin/zsh", &stamps).as_deref(),
            Some(fresh_str.as_str())
        );
        #[cfg(unix)]
        {
            let updated = resolved_path_slot().read().unwrap().clone().unwrap();
            let updated_dirs: Vec<PathBuf> = std::env::split_paths(&updated).collect();
            assert!(
                updated_dirs.contains(&fresh_bin),
                "successful refresh must update resolved_path_slot with fresh login PATH: {updated_dirs:?}"
            );
        }
    }

    #[test]
    fn shell_path_cache_rejects_nul_newline_oversized_symlink_and_permissive_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_file = tmp.path().join("shell-path.cache");
        let stamps = vec![];

        // 1. write_shell_path_cache refuses NUL, LF, CR, empty, and >64 KiB paths.
        for bad in [
            "",
            "/usr/bin\0/evil",
            "/usr/bin\n/evil",
            "/usr/bin\r/evil",
        ] {
            write_shell_path_cache(&cache_file, "/bin/zsh", &stamps, bad);
            assert!(!cache_file.exists(), "unsafe PATH {bad:?} must not be cached");
        }
        let oversized = "/bin:".repeat(14_000);
        write_shell_path_cache(&cache_file, "/bin/zsh", &stamps, &oversized);
        assert!(!cache_file.exists(), "oversized PATH must not be cached");

        // 2. Hand-crafted corrupted cache files containing NUL / newline are rejected on read.
        for bad_json_path in ["/usr/bin\\u0000/evil", "/usr/bin\\n/evil", "/usr/bin\\r/evil"] {
            let raw = format!(
                "{{\"version\":{},\"shell\":\"/bin/zsh\",\"stamps\":[],\"path\":\"{}\"}}",
                SHELL_PATH_CACHE_VERSION, bad_json_path
            );
            std::fs::write(&cache_file, raw.as_bytes()).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&cache_file, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert!(
                read_shell_path_cache(&cache_file, "/bin/zsh", &stamps).is_none(),
                "corrupted cache path {bad_json_path} must be rejected"
            );
        }
        let _ = std::fs::remove_file(&cache_file);

        // 3. Valid cache succeeds at 0o600, but symlinked or world/group-accessible cache is rejected on Unix.
        write_shell_path_cache(&cache_file, "/bin/zsh", &stamps, "/usr/local/bin:/usr/bin");
        assert_eq!(
            read_shell_path_cache(&cache_file, "/bin/zsh", &stamps).as_deref(),
            Some("/usr/local/bin:/usr/bin")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sym_cache = tmp.path().join("symlink-shell-path.cache");
            std::os::unix::fs::symlink(&cache_file, &sym_cache).unwrap();
            assert!(
                read_shell_path_cache(&sym_cache, "/bin/zsh", &stamps).is_none(),
                "symlinked shell-path.cache must be rejected"
            );

            std::fs::set_permissions(&cache_file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                read_shell_path_cache(&cache_file, "/bin/zsh", &stamps).is_none(),
                "group/world-readable shell-path.cache must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_with_timeout_reaps_grandchild_holding_stdout() {
        let started = std::time::Instant::now();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "(sleep 30) & sleep 30"])
            .stdin(std::process::Stdio::null());
        let out = run_with_timeout(&mut cmd, Duration::from_millis(250));
        assert!(out.is_none(), "timed-out command with grandchild must return None");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "run_with_timeout must not deadlock waiting on grandchild stdout pipe"
        );
    }

    #[cfg(windows)]
    #[test]
    fn registry_path_is_read_and_expanded() {
        let p = registry_path();
        // The system PATH always has System32; %SystemRoot% must have been expanded
        assert!(p.iter().any(|x| x.to_string_lossy().to_lowercase().ends_with(r"\system32")), "{p:?}");
        assert!(p.iter().all(|x| !x.to_string_lossy().contains('%')), "{p:?}");
        let mut v = vec![PathBuf::from(r"C:\Windows\System32")];
        push_unique(&mut v, PathBuf::from(r"c:\windows\system32\"));
        assert_eq!(v.len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn find_in_path_dirs_skips_extensionless_shims_and_short_circuits() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = tmp.path().join("bin1");
        let d2 = tmp.path().join("bin2");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        // Extensionless POSIX shim beside `.cmd` shim (npm layout on Windows)
        std::fs::write(d1.join("tool"), "#!/bin/sh\necho hi\n").unwrap();
        std::fs::write(d1.join("tool.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(d2.join("tool.exe"), b"MZ").unwrap();

        let dirs = vec![d1.clone(), d1.clone(), d2.clone()];
        let all = find_in_path_dirs("tool", &dirs, Some(".EXE;.CMD;.BAT"), false);
        assert_eq!(all, vec![d1.join("tool.cmd"), d2.join("tool.exe")]);

        let first = find_in_path_dirs("tool", &dirs, Some(".EXE;.CMD;.BAT"), true);
        assert_eq!(first, vec![d1.join("tool.cmd")]);

        // Explicit extension still matches bare filename when requested.
        let explicit = find_in_path_dirs("tool.cmd", &dirs, Some(".EXE;.CMD;.BAT"), true);
        assert_eq!(explicit, vec![d1.join("tool.cmd")]);
    }

    #[test]
    fn tool_version_cache_hits_invalidates_on_change_and_rejects_unsafe_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_file = tmp.path().join("tool-versions.cache");
        let bin = tmp.path().join("demo-tool");
        std::fs::write(&bin, b"v1-binary-payload").unwrap();
        // Use a test-local cache slot so parallel tests calling `invalidate_tool_version_cache()`
        // on the process-global slot cannot race this test's generation counter.
        let slot = Mutex::new(ToolVersionCacheState::default());

        let (hit, gen0) = lookup_cached_tool_version_in(&slot, &cache_file, &bin);
        assert!(hit.is_none());
        store_cached_tool_version_in(&slot, &cache_file, &bin, "1.2.3", gen0);
        assert_eq!(
            lookup_cached_tool_version_in(&slot, &cache_file, &bin)
                .0
                .as_deref(),
            Some("1.2.3")
        );

        // Reloading from disk after clearing in-memory slot still hits.
        {
            let mut st = slot.lock().unwrap();
            st.loaded_path = None;
            st.entries.clear();
        }
        assert_eq!(
            lookup_cached_tool_version_in(&slot, &cache_file, &bin)
                .0
                .as_deref(),
            Some("1.2.3")
        );

        // Changing binary size invalidates the cached version.
        std::fs::write(&bin, b"v2-binary-payload-longer").unwrap();
        let (hit2, gen1) = lookup_cached_tool_version_in(&slot, &cache_file, &bin);
        assert!(hit2.is_none());

        // Unsafe version strings (newlines/NUL) are never cached.
        store_cached_tool_version_in(&slot, &cache_file, &bin, "1.2.3\nevil", gen1);
        assert!(lookup_cached_tool_version_in(&slot, &cache_file, &bin).0.is_none());

        // Stale probe started before `invalidate_tool_version_cache_in` must not resurrect entries.
        let (_, before_inv_gen) = lookup_cached_tool_version_in(&slot, &cache_file, &bin);
        invalidate_tool_version_cache_in(&slot, &cache_file);
        store_cached_tool_version_in(&slot, &cache_file, &bin, "stale-old-version", before_inv_gen);
        assert!(lookup_cached_tool_version_in(&slot, &cache_file, &bin).0.is_none());
        assert!(!cache_file.exists(), "stale store must not recreate invalidated cache file");

        // Concurrent stores across multiple threads must serialize disk writes without losing entries.
        let bins: Vec<PathBuf> = (0..6)
            .map(|i| {
                let p = tmp.path().join(format!("concurrent-bin-{i}"));
                std::fs::write(&p, format!("payload-{i}")).unwrap();
                p
            })
            .collect();
        let (_, conc_gen) = lookup_cached_tool_version_in(&slot, &cache_file, &bins[0]);
        std::thread::scope(|s| {
            for (i, p) in bins.iter().enumerate() {
                let slot_ref = &slot;
                let cf = &cache_file;
                s.spawn(move || {
                    store_cached_tool_version_in(slot_ref, cf, p, &format!("2.0.{i}"), conc_gen);
                });
            }
        });
        {
            let mut st = slot.lock().unwrap();
            st.loaded_path = None;
            st.entries.clear();
        }
        for (i, p) in bins.iter().enumerate() {
            assert_eq!(
                lookup_cached_tool_version_in(&slot, &cache_file, p)
                    .0
                    .as_deref(),
                Some(format!("2.0.{i}").as_str()),
                "concurrent cache write lost entry {i}"
            );
        }

        // Reject oversized cache files cleanly.
        let huge_cache = tmp.path().join("huge-tool-versions.cache");
        std::fs::write(&huge_cache, vec![b' '; (MAX_TOOL_VERSION_CACHE_FILE_BYTES + 16) as usize])
            .unwrap();
        assert!(read_tool_version_cache_file(&huge_cache).is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sym_cache = tmp.path().join("symlink-tool-versions.cache");
            std::os::unix::fs::symlink(&cache_file, &sym_cache).unwrap();
            assert!(
                read_tool_version_cache_file(&sym_cache).is_empty(),
                "symlinked tool-versions.cache must be rejected"
            );

            std::fs::set_permissions(&cache_file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                read_tool_version_cache_file(&cache_file).is_empty(),
                "group/world-readable tool-versions.cache must be rejected"
            );
        }
    }
}
