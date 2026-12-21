//! Detect which AI coding tools are installed on this machine, and fix up the daemon's PATH.

use yi_proto::{DaemonSettings, SessionKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Processes started by systemd / launchd have a short PATH without directories like nvm or ~/.local/bin,
/// and don't get API keys exported in rc files (e.g. CURSOR_API_KEY) either.
/// Fetch the environment from a login shell: merge PATH, and only fill in other variables that are missing; then add common install directories.
/// On Windows, merge the current user and system PATH from the registry instead, since the daemon's inherited PATH
/// predates any installer that ran after it started.
/// Runs at startup and again on `tools.detect`, so tools installed while the daemon runs are found without restarting it.
pub fn fix_path() {
    #[cfg(unix)]
    let login = login_shell_env();
    #[cfg(unix)]
    for (k, v) in &login {
        if k != "PATH" && !SKIP_ENV.contains(&k.as_str()) && std::env::var_os(k).is_none() {
            std::env::set_var(k, v);
        }
    }

    let mut parts: Vec<PathBuf> = Vec::new();
    let inherited: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();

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
    if let Some((_, login)) = login.iter().find(|(k, _)| k == "PATH") {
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
    // Only write when something changed: on refresh other threads are running, and set_var races with C code calling getenv
    if let Ok(joined) = std::env::join_paths(parts) {
        if std::env::var_os("PATH").as_deref() != Some(joined.as_os_str()) {
            std::env::set_var("PATH", joined);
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
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > t => {
                kill_group(&mut child);
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                kill_group(&mut child);
                return None;
            }
        }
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
    let Some(path) = std::env::var_os("PATH") else {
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

pub(crate) fn version_of(p: &Path) -> Option<String> {
    version_of_timeout(p, Duration::from_secs(8))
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
}
