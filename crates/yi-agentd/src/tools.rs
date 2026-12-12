//! Detect which AI coding tools are installed on this machine, and fix up the daemon's PATH.

use yi_proto::{DaemonSettings, ToolInfo, ToolKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default executable names for each tool (tried in order)
fn binary_names(kind: ToolKind) -> &'static [&'static str] {
    match kind {
        ToolKind::Claude => &["claude"],
        ToolKind::Codex => &["codex"],
        ToolKind::Cursor => &["cursor-agent", "agent"],
        ToolKind::Kiro => &["kiro-cli"],
        ToolKind::Qoder => &["qodercli"],
        ToolKind::Codebuddy => &["codebuddy", "cbc"],
        ToolKind::Antigravity => &["agy"],
        ToolKind::Opencode => &["opencode"],
        ToolKind::Pi => &["pi"],
        ToolKind::Acp | ToolKind::Shell | ToolKind::Files | ToolKind::Browser => &[],
    }
}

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

    let mut parts: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();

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
    let common: Vec<PathBuf> = if cfg!(windows) {
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let appdata = std::env::var("APPDATA").unwrap_or_default();
        vec![
            home.join(".local").join("bin"),
            PathBuf::from(&appdata).join("npm"),
            PathBuf::from(&local).join("Kiro-Cli"),
            PathBuf::from(&local).join("cursor-agent"),
            // Qoder's install script puts it under ~/.qoder/bin/qodercli/, not on PATH
            home.join(".qoder").join("bin").join("qodercli"),
            // Antigravity CLI's install.ps1
            PathBuf::from(&local).join("agy").join("bin"),
            // OpenCode's default install directory
            home.join(".opencode").join("bin"),
            PathBuf::from(&local).join("opencode"),
            // Pi managed install directory
            home.join(".pi").join("bin"),
            PathBuf::from(&local).join("pi").join("bin"),
        ]
    } else {
        vec![
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            home.join(".claude/local"),
            home.join(".qoder/bin/qodercli"),
            home.join(".opencode/bin"),
            home.join(".pi/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/opt/homebrew/bin"),
        ]
    };
    for p in common {
        if p.is_dir() {
            push_unique(&mut parts, p);
        }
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

#[cfg(unix)]
fn login_shell_env() -> Vec<(String, String)> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
    // -i reads .bashrc (where nvm and API keys usually live); wrap the output in markers so anything printed by rc files doesn't get mixed in
    let Some(out) = run_with_timeout(
        std::process::Command::new(&shell)
            .args(["-lic", "printf '__AH__'; env -0; printf '__AH__'"])
            .stdin(std::process::Stdio::null()),
        Duration::from_secs(5),
    ) else {
        return vec![];
    };
    parse_env_block(&String::from_utf8_lossy(&out))
}

#[cfg(unix)]
fn parse_env_block(s: &str) -> Vec<(String, String)> {
    let Some(start) = s.find("__AH__").map(|i| i + 6) else {
        return vec![];
    };
    let Some(end) = s[start..].rfind("__AH__").map(|i| i + start) else {
        return vec![];
    };
    s[start..end]
        .split('\0')
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn run_with_timeout(cmd: &mut std::process::Command, t: Duration) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > t => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return None,
        }
    }
    let mut buf = vec![];
    child.stdout.take()?.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Find an executable on PATH
pub fn which(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".into())
            .split(';')
            .map(|s| s.to_ascii_lowercase())
            .chain(std::iter::once(String::new()))
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let cand = dir.join(format!("{name}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Resolve the program a tool should run: the override in settings first, then PATH
pub fn resolve(kind: ToolKind, settings: &DaemonSettings) -> Option<PathBuf> {
    if let Some(o) = settings.tools.get(kind.as_str()) {
        if !o.command.is_empty() {
            return which(&o.command).or_else(|| Some(PathBuf::from(&o.command)));
        }
    }
    if kind == ToolKind::Shell {
        return Some(PathBuf::from(default_shell()));
    }
    // Files and Browser sessions have no coding-tool executable; report a placeholder so the tool shows as available
    if matches!(kind, ToolKind::Files | ToolKind::Browser) {
        return Some(PathBuf::new());
    }
    if kind == ToolKind::Acp {
        return settings
            .acp_agents
            .iter()
            .filter(|a| a.enabled)
            .find_map(crate::acp_agents::resolve_program);
    }
    binary_names(kind).iter().find_map(|n| which(n))
}

pub fn default_shell() -> String {
    if cfg!(windows) {
        if which("pwsh").is_some() {
            "pwsh".into()
        } else {
            "powershell".into()
        }
    } else {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into())
    }
}

pub fn extra_args(kind: ToolKind, settings: &DaemonSettings) -> Vec<String> {
    settings
        .tools
        .get(kind.as_str())
        .map(|o| o.extra_args.clone())
        .unwrap_or_default()
}

pub fn detect(settings: &DaemonSettings) -> Vec<ToolInfo> {
    ToolKind::ALL
        .into_iter()
        .map(|kind| {
            let path = resolve(kind, settings);
            let version = match (&path, kind) {
                (Some(p), k) if !matches!(k, ToolKind::Shell | ToolKind::Acp) && k.has_process() => version_of(p),
                _ => None,
            };
            ToolInfo {
                kind,
                available: path.is_some(),
                path: path.filter(|_| kind.has_process() && kind != ToolKind::Acp).map(|p| p.display().to_string()),
                version,
                structured: !matches!(kind, ToolKind::Shell | ToolKind::Files | ToolKind::Browser),
                oauth_isolation: match kind {
                    ToolKind::Claude | ToolKind::Codex => yi_proto::AccountIsolation::Isolated,
                    _ => yi_proto::AccountIsolation::HostActive,
                },
                account_count: 0,
                active_account_id: None,
                active_account_label: None,
            }
        })
        .collect()
}

static NO_DAEMON: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, bool>>> = std::sync::OnceLock::new();

/// Drop what was learned from a tool's --help, after an upgrade may have changed it
pub fn forget_probes() {
    if let Some(c) = NO_DAEMON.get() {
        c.lock().unwrap().clear();
    }
}

/// Whether terminal-mode Codex needs --no-daemon. Newer Codex's interactive UI connects to a shared background service by default,
/// which keeps holding the session after exit, so chat mode's app-server later fails to continue it with "already has an active writer".
/// Older versions don't recognize the flag, so check --help first (cached by path)
pub fn codex_no_daemon(p: &Path) -> bool {
    let cache = NO_DAEMON.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap().get(p) {
        return *v;
    }
    let mut cmd = crate::adapters::std_command(p, &["--help".to_string()]);
    cmd.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Some(out) = run_with_timeout(&mut cmd, Duration::from_secs(8)) else {
        return false;
    };
    let v = String::from_utf8_lossy(&out).contains("--no-daemon");
    cache.lock().unwrap().insert(p.to_path_buf(), v);
    v
}

fn version_of(p: &Path) -> Option<String> {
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
    fn push_unique_ignores_trailing_slash() {
        let mut v = vec![PathBuf::from("/a/bin")];
        push_unique(&mut v, PathBuf::from("/a/bin/"));
        push_unique(&mut v, PathBuf::new());
        assert_eq!(v.len(), 1);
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
}
