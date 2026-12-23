//! Local IPC: ~/.yi-console/yi-agentd.sock (0600) on Unix, a named pipe on Windows.
//! yi-agentd listens on no TCP ports; remote access goes through SSH exec `yi-agentd bridge` or the relay.

use crate::hub::Hub;
use anyhow::Result;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

tokio::task_local! {
    /// Process id of the local IPC client, when the OS reports it. The desktop gateway binds its ticket to it.
    pub static PEER_PID: Option<u32>;
}

pub trait Duplex: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Duplex for T {}

#[cfg(unix)]
fn verify_peer_uid(stream: &tokio::net::UnixStream) -> std::io::Result<()> {
    let my_uid = unsafe { libc::getuid() };
    let cred = stream.peer_cred()?;
    if cred.uid() != my_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Refusing IPC connection with peer uid {} (expected {})",
                cred.uid(),
                my_uid
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
async fn connect_verified(path: &std::path::Path) -> std::io::Result<tokio::net::UnixStream> {
    crate::paths::validate_socket_path_for_connect(path)?;
    let stream = tokio::net::UnixStream::connect(path).await?;
    verify_peer_uid(&stream)?;
    Ok(stream)
}

#[cfg(unix)]
pub async fn connect() -> std::io::Result<impl Duplex> {
    let path = crate::paths::socket_path();
    connect_verified(&path).await
}

#[cfg(windows)]
pub async fn connect() -> std::io::Result<impl Duplex> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let name = crate::paths::pipe_name();
    for _ in 0..20 {
        match ClientOptions::new().open(&name) {
            Ok(c) => return Ok(c),
            // All instances busy; wait a moment
            Err(e) if e.raw_os_error() == Some(231) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            Err(e) if e.raw_os_error() == Some(5) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "The daemon is running under different privileges (e.g. Administrator), so this process cannot connect. \
                     Stop the existing yi-agentd.exe process and reconnect.",
                ))
            }
            Err(e) => return Err(e),
        }
    }
    ClientOptions::new().open(&name)
}

/// The pipe is accessible only to the current user (by SID, regardless of running as admin) and SYSTEM;
/// the integrity level is set to Medium, so a daemon running as admin can still be reached by a normally privileged app
#[cfg(windows)]
mod pipe_sec {
    use std::ffi::c_void;
    use std::io;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub struct PipeSecurity {
        sd: *mut c_void,
        pub attrs: SECURITY_ATTRIBUTES,
    }

    // The security descriptor is read-only after creation, so using it across threads is fine
    unsafe impl Send for PipeSecurity {}
    unsafe impl Sync for PipeSecurity {}

    impl Drop for PipeSecurity {
        fn drop(&mut self) {
            unsafe { LocalFree(self.sd) };
        }
    }

    fn user_sid() -> io::Result<String> {
        unsafe {
            let mut tok: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut len = 0u32;
            GetTokenInformation(tok, TokenUser, null_mut(), 0, &mut len);
            let mut buf = vec![0u8; len as usize];
            let ok = GetTokenInformation(tok, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
            CloseHandle(tok);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let tu = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut s: *mut u16 = null_mut();
            if ConvertSidToStringSidW(tu.User.Sid, &mut s) == 0 {
                return Err(io::Error::last_os_error());
            }
            let n = (0..).take_while(|&i| *s.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s.cast());
            Ok(sid)
        }
    }

    pub fn new() -> io::Result<PipeSecurity> {
        let sddl = format!("D:P(A;;GA;;;{})(A;;GA;;;SY)S:(ML;;NW;;;ME)", user_sid()?);
        let w: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd: *mut c_void = null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PipeSecurity {
            sd,
            attrs: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            },
        })
    }
}

/// A bound local endpoint. Binding comes first in `serve`: only the process that wins it may touch the database,
/// so a second daemon started by accident (concurrent bridges, login autostart) exits without side effects
#[cfg(unix)]
pub struct Listener {
    listener: tokio::net::UnixListener,
    path: std::path::PathBuf,
    /// Single-instance lock, held for the life of the process
    _lock: std::fs::File,
}

/// Remove the socket on exit. Drop runs before the fields are dropped, i.e. while we still hold the lock,
/// so it can't delete the socket of a daemon that has just taken over
#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
pub async fn bind() -> Result<Listener> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;
    // A failed connect alone doesn't prove the socket is stale (the daemon may just be busy), so deleting on that basis
    // could orphan a live daemon. Whoever holds the lock owns the socket; the lock goes away with the process, even on a crash
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(crate::paths::lock_path())?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        anyhow::bail!(yi_proto::AppError::coded(
            yi_proto::error_codes::ALREADY_EXISTS,
            "transport.alreadyRunning",
            "yi-agentd is already running",
        ));
    }
    let path = crate::paths::socket_path();
    let uid = unsafe { libc::getuid() };
    if path != crate::paths::base_dir().join("yi-agentd.sock") {
        if let Some(parent) = path.parent() {
            crate::paths::ensure_private_dir(parent, uid)?;
        }
    }
    // Daemons from before the lock existed don't hold it: if one still answers (owned by us), leave it alone
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Refusing to bind symlinked socket path: {}", path.display()),
            ));
        }
        match tokio::net::UnixStream::connect(&path).await {
            Ok(stream) => {
                verify_peer_uid(&stream)?;
                anyhow::bail!(yi_proto::AppError::coded(
                    yi_proto::error_codes::ALREADY_EXISTS,
                    "transport.alreadyRunning",
                    "yi-agentd is already running",
                ));
            }
            Err(_) => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let listener = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    crate::info!("listening on {}", path.display());
    Ok(Listener { listener, path, _lock: lock })
}

#[cfg(unix)]
pub async fn serve(l: Listener, hub: Arc<Hub>) -> Result<()> {
    // Owned by this future: when the daemon shuts down, select! drops it, which removes the socket and releases the lock
    let my_uid = unsafe { libc::getuid() };
    loop {
        let (stream, _) = l.listener.accept().await?;
        let cred = match stream.peer_cred() {
            Ok(c) => c,
            Err(e) => {
                crate::warn!("rejecting local IPC peer without credentials: {e}");
                continue;
            }
        };
        if cred.uid() != my_uid {
            crate::warn!(
                "rejecting local IPC peer with mismatched uid {} (expected {})",
                cred.uid(),
                my_uid
            );
            continue;
        }
        let hub = hub.clone();
        let pid = cred.pid().and_then(|p| u32::try_from(p).ok());
        tokio::spawn(PEER_PID.scope(pid, async move {
            let (r, w) = tokio::io::split(stream);
            crate::server::serve_conn(hub, r, w, "local").await;
        }));
    }
}

#[cfg(windows)]
pub struct Listener {
    name: String,
    sec: pipe_sec::PipeSecurity,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
fn create_pipe(
    name: &str,
    sec: &pipe_sec::PipeSecurity,
    first: bool,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    let mut attrs = sec.attrs;
    // Safety: the security descriptor attrs points to is valid while sec lives, and create only reads it
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&mut attrs as *mut SECURITY_ATTRIBUTES).cast())
    }
}

#[cfg(windows)]
pub async fn bind() -> Result<Listener> {
    let name = crate::paths::pipe_name();
    if connect().await.is_ok() {
        anyhow::bail!(yi_proto::AppError::coded(
            yi_proto::error_codes::ALREADY_EXISTS,
            "transport.alreadyRunning",
            "yi-agentd is already running",
        ));
    }
    let sec = pipe_sec::new()?;
    // first_pipe_instance makes creation atomic: it fails with access denied if another process already owns the name
    let server = create_pipe(&name, &sec, true).map_err(|e| {
        if e.raw_os_error() == Some(5) {
            yi_proto::AppError::coded(
                yi_proto::error_codes::ALREADY_EXISTS,
                "transport.alreadyRunning",
                "yi-agentd is already running",
            )
            .into()
        } else {
            anyhow::Error::from(e)
        }
    })?;
    crate::info!("listening on {name}");
    Ok(Listener { name, sec, server })
}

#[cfg(windows)]
fn pipe_client_pid(pipe: &tokio::net::windows::named_pipe::NamedPipeServer) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut pid = 0u32;
    // Safety: the handle belongs to a connected pipe instance that outlives this call
    let ok = unsafe { windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(pipe.as_raw_handle() as _, &mut pid) };
    (ok != 0 && pid != 0).then_some(pid)
}

#[cfg(windows)]
pub async fn serve(l: Listener, hub: Arc<Hub>) -> Result<()> {
    let Listener { name, sec, mut server } = l;
    loop {
        server.connect().await?;
        let client = server;
        server = create_pipe(&name, &sec, false)?;
        let hub = hub.clone();
        let pid = pipe_client_pid(&client);
        tokio::spawn(PEER_PID.scope(pid, async move {
            let (r, w) = tokio::io::split(client);
            crate::server::serve_conn(hub, r, w, "local").await;
        }));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn unix_connect_verified_checks_peer_uid_and_rejects_symlinks() {
        let uid = unsafe { libc::getuid() };
        let tmp = tempfile::tempdir().unwrap();
        let sock_dir = tmp.path().join("sockdir");
        crate::paths::ensure_private_dir(&sock_dir, uid).unwrap();
        let sock_path = sock_dir.join("test.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let accept_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            verify_peer_uid(&stream).unwrap();
        });

        let client = connect_verified(&sock_path).await.unwrap();
        verify_peer_uid(&client).unwrap();
        accept_task.await.unwrap();

        // Symlinked socket path must be rejected before connecting
        let link_path = sock_dir.join("link.sock");
        std::os::unix::fs::symlink(&sock_path, &link_path).unwrap();
        let err = connect_verified(&link_path).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        // Insecure parent directory mode must be rejected before connecting
        std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mode_err = connect_verified(&sock_path).await.unwrap_err();
        assert_eq!(mode_err.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
