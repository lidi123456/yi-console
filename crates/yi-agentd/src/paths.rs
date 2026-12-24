//! All of yi-agentd's local files live under ~/.yi-console.

use std::path::PathBuf;

pub fn home() -> PathBuf {
    // On Windows, dirs::home_dir() uses SHGetKnownFolderPath and ignores USERPROFILE; honor USERPROFILE in isolated E2E runs.
    #[cfg(windows)]
    if std::env::var_os("YI_CONSOLE_HOME").is_some_and(|v| !v.is_empty()) {
        if let Some(p) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return PathBuf::from(p);
        }
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn base_dir() -> PathBuf {
    if let Ok(p) = std::env::var("YI_CONSOLE_HOME") {
        return PathBuf::from(p);
    }
    home().join(".yi-console")
}

/// Initialize a single process-wide isolated `YI_CONSOLE_HOME` for unit/chaos tests so parallel
/// test threads never race or overwrite `YI_CONSOLE_HOME` mid-flight.
#[cfg(test)]
pub fn ensure_test_home() -> PathBuf {
    static TEST_HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    TEST_HOME
        .get_or_init(|| {
            if let Some(existing) = std::env::var_os("YI_CONSOLE_HOME").filter(|v| !v.is_empty()) {
                let p = PathBuf::from(existing);
                let _ = std::fs::create_dir_all(&p);
                return p;
            }
            let p = std::env::temp_dir().join(format!("yi-agentd-test-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&p);
            std::env::set_var("YI_CONSOLE_HOME", &p);
            p
        })
        .clone()
}

pub fn ensure_base() -> std::io::Result<PathBuf> {
    let d = base_dir();
    std::fs::create_dir_all(&d)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
    }
    Ok(d)
}

pub fn db_path() -> PathBuf {
    base_dir().join("yi-agentd.db")
}

pub fn settings_path() -> PathBuf {
    base_dir().join("settings.json")
}

/// Single-instance lock for the daemon (Unix; on Windows the named pipe itself is the lock)
#[cfg(unix)]
pub fn lock_path() -> PathBuf {
    base_dir().join("yi-agentd.lock")
}

pub fn log_path() -> PathBuf {
    base_dir().join("yi-agentd.log")
}

#[cfg(unix)]
pub fn is_safe_private_dir(dir: &std::path::Path, uid: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_dir()
        && meta.uid() == uid
        && (meta.permissions().mode() & 0o077) == 0
}

#[cfg(unix)]
pub fn validate_private_dir(dir: &std::path::Path, uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Refusing to use symlinked socket directory: {}", dir.display()),
        ));
    }
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Socket parent path is not a directory: {}", dir.display()),
        ));
    }
    if meta.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Refusing to use socket directory owned by uid {} (expected {}): {}",
                meta.uid(),
                uid,
                dir.display()
            ),
        ));
    }
    if (meta.permissions().mode() & 0o077) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Refusing to use socket directory with insecure mode {:o}: {}",
                meta.permissions().mode() & 0o777,
                dir.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub fn ensure_private_dir(dir: &std::path::Path, uid: u32) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    validate_private_dir(dir, uid)
}

#[cfg(unix)]
fn socket_hash(base: &std::path::Path) -> u32 {
    base.to_string_lossy()
        .bytes()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x100000001b3)
        }) as u32
}

/// Resolve the Unix IPC socket path for `base` (kept identical to `yi_client::localipc::socket_path_for`).
///
/// Unix socket paths are limited to ~104-108 bytes; when the primary path under `base` is `>= 100`
/// bytes, prefer `$XDG_RUNTIME_DIR` when it is an existing, non-symlink, user-owned `0700` dir,
/// otherwise fall back to `/tmp/yi-console-{uid}/s-{hash}.sock` inside a private `0700` dir.
#[cfg(unix)]
pub fn socket_path_for(
    base: &std::path::Path,
    xdg_runtime_dir: Option<&std::path::Path>,
    uid: u32,
) -> PathBuf {
    let p = base.join("yi-agentd.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let h = socket_hash(base);
    if let Some(xdg) = xdg_runtime_dir.filter(|d| d.is_absolute()) {
        if is_safe_private_dir(xdg, uid) {
            let cand = xdg.join(format!("yi-console-{h:08x}.sock"));
            if cand.as_os_str().len() < 100 {
                return cand;
            }
        }
    }
    PathBuf::from(format!("/tmp/yi-console-{uid}/s-{h:08x}.sock"))
}

#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    let xdg = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    socket_path_for(&base_dir(), xdg.as_deref(), uid)
}

/// Validate a Unix socket path (and its private parent directory when using a fallback path)
/// prior to connecting so a pre-created symlink or world-writable directory cannot hijack IPC.
#[cfg(unix)]
pub fn validate_socket_path_for_connect(path: &std::path::Path) -> std::io::Result<()> {
    let uid = unsafe { libc::getuid() };
    let primary = base_dir().join("yi-agentd.sock");
    if path != primary {
        if let Some(parent) = path.parent() {
            validate_private_dir(parent, uid)?;
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing to connect to symlinked socket path: {}", path.display()),
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    // With YI_CONSOLE_HOME set (isolated test environment), use a separate pipe keyed by a hash of the data directory, so we don't connect to the daemon in real use
    if std::env::var_os("YI_CONSOLE_HOME").is_some_and(|v| !v.is_empty()) {
        let h = base_dir()
            .to_string_lossy()
            .bytes()
            .fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        return format!(r"\\.\pipe\yi-console-{user}-{:08x}", h as u32);
    }
    format!(r"\\.\pipe\yi-console-{user}")
}

/// Expand paths starting with `~` to absolute paths; `~/.yi-console` honors `YI_CONSOLE_HOME` (`base_dir()`)
pub fn expand(p: &str) -> PathBuf {
    if p == "~" || p.is_empty() {
        return home();
    }
    if p == "~/.yi-console" || p == "~\\.yi-console" {
        return base_dir();
    }
    if let Some(rest) = p.strip_prefix("~/.yi-console/").or_else(|| p.strip_prefix("~\\.yi-console\\")) {
        return base_dir().join(rest);
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return home().join(rest);
    }
    PathBuf::from(p)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn socket_fallback_prefers_private_xdg_and_matches_client_path() {
        let uid = unsafe { libc::getuid() };
        let short_base = PathBuf::from("/tmp/yi-short");
        assert_eq!(
            socket_path_for(&short_base, None, uid),
            short_base.join("yi-agentd.sock")
        );
        assert_eq!(
            socket_path_for(&short_base, None, uid),
            yi_client::localipc::socket_path_for(&short_base, None, uid)
        );

        let deep_base = PathBuf::from(format!("/tmp/{}", "a".repeat(110)));
        // Valid private 0700 XDG_RUNTIME_DIR is preferred over /tmp fallback
        let tmp = tempfile::tempdir().unwrap();
        let xdg_ok = tmp.path().join("xdg");
        std::fs::create_dir(&xdg_ok).unwrap();
        std::fs::set_permissions(&xdg_ok, std::fs::Permissions::from_mode(0o700)).unwrap();
        let p_xdg = socket_path_for(&deep_base, Some(&xdg_ok), uid);
        assert_eq!(p_xdg.parent(), Some(xdg_ok.as_path()));
        assert_eq!(
            p_xdg,
            yi_client::localipc::socket_path_for(&deep_base, Some(&xdg_ok), uid)
        );

        // World-readable XDG_RUNTIME_DIR (0755) is rejected -> falls back to /tmp/yi-console-{uid}/s-{hash}.sock
        std::fs::set_permissions(&xdg_ok, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p_tmp = socket_path_for(&deep_base, Some(&xdg_ok), uid);
        assert_eq!(
            p_tmp.parent(),
            Some(PathBuf::from(format!("/tmp/yi-console-{uid}")).as_path())
        );
        assert!(p_tmp
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("s-") && n.ends_with(".sock")));
        assert_eq!(
            p_tmp,
            yi_client::localipc::socket_path_for(&deep_base, Some(&xdg_ok), uid)
        );

        // Symlinked XDG_RUNTIME_DIR is rejected
        let xdg_link = tmp.path().join("xdg-link");
        let xdg_real = tmp.path().join("xdg-real");
        std::fs::create_dir(&xdg_real).unwrap();
        std::fs::set_permissions(&xdg_real, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&xdg_real, &xdg_link).unwrap();
        let p_sym = socket_path_for(&deep_base, Some(&xdg_link), uid);
        assert_eq!(p_sym, p_tmp);
        assert_eq!(
            p_sym,
            yi_client::localipc::socket_path_for(&deep_base, Some(&xdg_link), uid)
        );
    }

    #[test]
    fn ensure_private_dir_sets_0700_and_rejects_symlinks_and_loose_modes() {
        let uid = unsafe { libc::getuid() };
        let tmp = tempfile::tempdir().unwrap();

        let created = tmp.path().join("private-sock-dir");
        ensure_private_dir(&created, uid).unwrap();
        let mode = std::fs::metadata(&created).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        // Loosening permissions causes validation to reject
        std::fs::set_permissions(&created, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = ensure_private_dir(&created, uid).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        // Pre-existing symlink is rejected
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = tmp.path().join("symlink-sock-dir");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let sym_err = ensure_private_dir(&link, uid).unwrap_err();
        assert_eq!(sym_err.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
