//! Direct local IPC connection to a running yi-agentd daemon (~/.yi-console/yi-agentd.sock on Unix, named pipe on Windows).

use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncWrite};

pub trait LocalStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> LocalStream for T {}

fn home() -> PathBuf {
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

/// Expand `~` / `~/.yi-console` paths identically to yi-agentd::paths::expand
pub fn expand_path(p: &str) -> PathBuf {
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

#[cfg(unix)]
fn is_safe_private_dir(dir: &std::path::Path, uid: u32) -> bool {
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
fn validate_private_dir(dir: &std::path::Path, uid: u32) -> std::io::Result<()> {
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
fn socket_hash(base: &std::path::Path) -> u32 {
    base.to_string_lossy()
        .bytes()
        .fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x100000001b3)
        }) as u32
}

/// Resolve the Unix IPC socket path for `base` (kept identical to `yi-agentd::paths::socket_path_for`).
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

#[cfg(windows)]
pub fn pipe_name() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let user: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if std::env::var_os("YI_CONSOLE_HOME").is_some_and(|v| !v.is_empty()) {
        let h = base_dir()
            .to_string_lossy()
            .bytes()
            .fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        return format!(r"\\.\pipe\yi-console-{user}-{:08x}", h as u32);
    }
    format!(r"\\.\pipe\yi-console-{user}")
}

#[cfg(unix)]
pub async fn connect() -> std::io::Result<impl LocalStream> {
    let path = socket_path();
    let uid = unsafe { libc::getuid() };
    if path != base_dir().join("yi-agentd.sock") {
        if let Some(parent) = path.parent() {
            validate_private_dir(parent, uid)?;
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing to connect to symlinked socket path: {}", path.display()),
            ));
        }
    }
    let stream = tokio::net::UnixStream::connect(&path).await?;
    let cred = stream.peer_cred()?;
    if cred.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Refusing to connect to daemon owned by uid {} (expected {})",
                cred.uid(),
                uid
            ),
        ));
    }
    Ok(stream)
}

#[cfg(windows)]
pub async fn connect() -> std::io::Result<impl LocalStream> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let name = pipe_name();
    for _ in 0..20 {
        match ClientOptions::new().open(&name) {
            Ok(c) => return Ok(c),
            Err(e) if e.raw_os_error() == Some(231) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            Err(e) if e.raw_os_error() == Some(5) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "The daemon is running with different privileges (e.g. Administrator) and cannot be reached by the current process. Stop the existing yi-agentd.exe and reconnect.",
                ))
            }
            Err(e) => return Err(e),
        }
    }
    ClientOptions::new().open(&name)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn socket_path_respects_unix_limit() {
        let p = socket_path();
        assert!(p.as_os_str().len() < 104, "{}", p.display());
    }
}
