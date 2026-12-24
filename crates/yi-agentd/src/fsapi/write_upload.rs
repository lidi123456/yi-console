#[cfg(any(windows, test))]
use super::strip_verbatim;
use super::{is_directory_err, map_not_found, mtime, MAX_RAW};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use yi_proto::{error_codes, AppError};

/// Upload: write base64 content to a file (files dropped onto the file tree). Refuses if it exists and overwrite is false
pub fn upload(path: &str, data: &str, overwrite: bool) -> Result<Value> {
    use base64::Engine;
    let p = crate::paths::expand(path);
    if let Ok(m) = std::fs::metadata(&p) {
        if m.is_dir() {
            return Err(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "fs.dirAlreadyExists",
                "A folder with the same name already exists",
            )
            .into());
        }
        if !overwrite {
            return Err(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "fs.alreadyExists",
                "A file with the same name already exists",
            )
            .into());
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.as_bytes())
        .map_err(|_| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "fs.invalidFileData",
                "Invalid file data",
            )
        })?;
    if bytes.len() as u64 > MAX_RAW {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "fs.tooLarge",
            "File exceeds the 50MB size limit",
        )
        .into());
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&p, bytes)?;
    let m = std::fs::metadata(&p)?;
    Ok(json!({ "path": p.display().to_string(), "size": m.len(), "modified": mtime(&m) }))
}

/// Strip Windows `\\?\` verbatim prefixes and normalize `/` to `\` for Win32 Shell APIs (`ILCreateFromPathW`, `ShellExecuteW`).
#[cfg(any(windows, test))]
pub(super) fn normalize_windows_shell_path(s: &str) -> String {
    strip_verbatim(s).replace('/', "\\")
}

/// Return the parent directory of a normalized Windows path for `ShellExecuteW` reveal fallback,
/// or `None` for filesystem roots (`C:\`, `\\server\share`) that have no physical parent folder.
#[cfg(any(windows, test))]
pub(super) fn windows_reveal_fallback_parent(clean: &str) -> Option<String> {
    let is_drive = |s: &str| s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':';
    let trimmed = clean.trim_end_matches('\\');
    if trimmed.is_empty() || is_drive(trimmed) {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix(r"\\") {
        let parts: Vec<&str> = rest.split('\\').filter(|p| !p.is_empty()).collect();
        if parts.len() <= 2 {
            return None;
        }
    }
    let idx = trimmed.rfind('\\')?;
    let parent = &trimmed[..idx];
    if parent.is_empty() {
        return None;
    }
    if is_drive(parent) {
        Some(format!("{parent}\\"))
    } else {
        Some(parent.to_string())
    }
}

#[cfg(windows)]
fn open_native_windows(path: &Path, reveal: bool) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{
        ILClone, ILCreateFromPathW, ILFindLastID, ILFree, ILRemoveLastID, SHOpenFolderAndSelectItems, ShellExecuteW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    struct PidlGuard(*mut ITEMIDLIST);
    impl Drop for PidlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { ILFree(self.0 as *const _) };
            }
        }
    }

    fn com_init_err(reveal: bool, cause: String) -> anyhow::Error {
        AppError::i18n(
            if reveal { "fs.revealFailed" } else { "fs.openFailed" },
            if reveal {
                format!("Failed to reveal in file manager: {cause}")
            } else {
                format!("Failed to open path: {cause}")
            },
        )
        .param("cause", cause)
        .into()
    }

    fn run_in_sta<F>(reveal: bool, f: F) -> Result<()>
    where
        F: FnOnce() -> Result<()> + Send + 'static,
    {
        unsafe {
            let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            if hr == RPC_E_CHANGED_MODE {
                // Reused worker thread is already MTA; Shell APIs require STA, so run on a short-lived STA thread.
                return std::thread::spawn(move || {
                    let hr_sta = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
                    if hr_sta != S_OK && hr_sta != S_FALSE {
                        return Err(com_init_err(reveal, format!("COM initialization failed: 0x{:08x}", hr_sta as u32)));
                    }
                    let _com = ComGuard;
                    f()
                })
                .join()
                .map_err(|_| com_init_err(reveal, "STA worker thread panicked".to_string()))?;
            }
            if hr != S_OK && hr != S_FALSE {
                return Err(com_init_err(reveal, format!("COM initialization failed: 0x{:08x}", hr as u32)));
            }
            let _com = ComGuard;
            f()
        }
    }

    unsafe fn try_open_parent_dir(clean: &str, open_w: &[u16]) -> bool {
        let Some(parent_dir) = windows_reveal_fallback_parent(clean) else {
            return false;
        };
        if !Path::new(&parent_dir).is_dir() {
            return false;
        }
        let parent_w: Vec<u16> = std::ffi::OsStr::new(&parent_dir).encode_wide().chain(Some(0)).collect();
        let rc = ShellExecuteW(
            std::ptr::null_mut(),
            open_w.as_ptr(),
            parent_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        ) as isize;
        rc > 32
    }

    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let clean = normalize_windows_shell_path(&resolved.to_string_lossy());

    run_in_sta(reveal, move || unsafe {
        let wide: Vec<u16> = std::ffi::OsStr::new(&clean).encode_wide().chain(Some(0)).collect();
        let open_w: Vec<u16> = "open\0".encode_utf16().collect();

        if reveal {
            let full_pidl = ILCreateFromPathW(wide.as_ptr());
            if full_pidl.is_null() {
                if try_open_parent_dir(&clean, &open_w) {
                    return Ok(());
                }
                let cause = format!("unable to locate {clean}");
                return Err(AppError::i18n(
                    "fs.revealFailed",
                    format!("Failed to reveal in file manager: {cause}"),
                )
                .param("cause", cause)
                .into());
            }
            // Keep `full_pidl` alive past `SHOpenFolderAndSelectItems`: `ILFindLastID` returns a pointer inside it.
            let _full_guard = PidlGuard(full_pidl);
            let parent_pidl = ILClone(full_pidl as *const _);
            let _parent_guard = PidlGuard(parent_pidl);

            let hr_sel = if !parent_pidl.is_null() && ILRemoveLastID(parent_pidl) != 0 {
                let child_pidl = ILFindLastID(full_pidl as *const _);
                if !child_pidl.is_null() && (*child_pidl).mkid.cb != 0 {
                    // Explicit `(parent, cidl=1, [child])` avoids `cidl=0` ambiguity on SFGAO_FOLDER archives (`.zip`/`.7z`/`.rar`) and directories.
                    let child_ptr = child_pidl as *const ITEMIDLIST;
                    SHOpenFolderAndSelectItems(parent_pidl as *const _, 1, &child_ptr, 0)
                } else {
                    SHOpenFolderAndSelectItems(full_pidl as *const _, 0, std::ptr::null(), 0)
                }
            } else {
                SHOpenFolderAndSelectItems(full_pidl as *const _, 0, std::ptr::null(), 0)
            };

            if hr_sel < 0 {
                // Fallback: open the containing folder directly if item selection fails, preserving original HRESULT on failure.
                if try_open_parent_dir(&clean, &open_w) {
                    return Ok(());
                }
                let cause = format!("0x{:08x}", hr_sel as u32);
                return Err(AppError::i18n(
                    "fs.revealFailed",
                    format!("Failed to reveal in file manager: {cause}"),
                )
                .param("cause", cause)
                .into());
            }
            return Ok(());
        }

        let rc = ShellExecuteW(
            std::ptr::null_mut(),
            open_w.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        ) as isize;
        if rc <= 32 {
            let cause = format!("Win32 ShellExecuteW code {rc}");
            return Err(AppError::i18n(
                "fs.openFailed",
                format!("Failed to open path: {cause}"),
            )
            .param("cause", cause)
            .into());
        }
        Ok(())
    })
}

/// Open with the system default program, or reveal in the file manager (local clients only)
pub fn open_native(path: &str, reveal: bool) -> Result<Value> {
    let p = crate::paths::expand(path);
    if !p.exists() {
        return Err(AppError::coded(
            error_codes::NOT_FOUND,
            "fs.notFound",
            format!("Path not found: {}", p.display()),
        )
        .param("path", p.display().to_string())
        .into());
    }
    #[cfg(windows)]
    {
        open_native_windows(&p, reveal)?;
        return Ok(Value::Null);
    }
    #[cfg(target_os = "macos")]
    {
        let abs = std::fs::canonicalize(&p).unwrap_or(p);
        let mut cmd = std::process::Command::new("/usr/bin/open");
        if reveal {
            cmd.arg("-R");
        }
        cmd.arg("--").arg(&abs);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        let out = cmd.output().map_err(|e| {
            let key = if reveal { "fs.revealFailed" } else { "fs.openFailed" };
            let msg = if reveal {
                format!("Failed to reveal in file manager: {e}")
            } else {
                format!("Failed to open path: {e}")
            };
            AppError::i18n(key, msg).param("cause", e.to_string())
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let cause = if stderr.is_empty() { out.status.to_string() } else { stderr };
            let key = if reveal { "fs.revealFailed" } else { "fs.openFailed" };
            let msg = if reveal {
                format!("Failed to reveal in file manager: {cause}")
            } else {
                format!("Failed to open path: {cause}")
            };
            return Err(AppError::i18n(key, msg).param("cause", cause).into());
        }
        Ok(Value::Null)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(if reveal { p.parent().unwrap_or(&p) } else { &p });
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd.spawn().map_err(|e| {
            let key = if reveal { "fs.revealFailed" } else { "fs.openFailed" };
            let msg = if reveal {
                format!("Failed to reveal in file manager: {e}")
            } else {
                format!("Failed to open path: {e}")
            };
            AppError::i18n(key, msg).param("cause", e.to_string())
        })?;
        Ok(Value::Null)
    }
}

/// Write a file. expect_modified / expect_size are the modification time and size seen when reading: if either differs, someone
/// (e.g. the agent) changed it in between, so refuse to overwrite. Comparing mtime alone misses changes within the same millisecond, or changes where a tool preserved mtime
pub fn write(
    path: &str,
    content: &str,
    expect_modified: Option<i64>,
    expect_size: Option<u64>,
    create_only: bool,
) -> Result<Value> {
    let p = crate::paths::expand(path);
    if create_only {
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            return Err(is_directory_err());
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(mut f) => {
                f.write_all(content.as_bytes())?;
                drop(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::metadata(&p).is_ok_and(|m| m.is_dir()) {
                    return Err(is_directory_err());
                }
                return Err(AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "fs.alreadyExists",
                    "A file with the same name already exists",
                )
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        match std::fs::metadata(&p) {
            Ok(m) if m.is_dir() => return Err(is_directory_err()),
            Ok(_) => {
                let mut f = std::fs::OpenOptions::new().write(true).open(&p)?;
                let m = f.metadata()?;
                let changed = expect_modified.is_some_and(|t| mtime(&m) != t)
                    || expect_size.is_some_and(|n| m.len() != n);
                if changed {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "fs.modifiedConflict",
                        "File was modified on disk after it was opened; reload before saving",
                    )
                    .into());
                }
                f.set_len(0)?;
                f.write_all(content.as_bytes())?;
                drop(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if expect_modified.is_some() || expect_size.is_some() {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "fs.modifiedConflict",
                        "File was modified on disk after it was opened; reload before saving",
                    )
                    .into());
                }
                let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&p)?;
                f.write_all(content.as_bytes())?;
                drop(f);
            }
            Err(e) => return Err(e.into()),
        }
    }
    let m = std::fs::metadata(&p)?;
    Ok(json!({ "path": p.display().to_string(), "size": m.len(), "modified": mtime(&m) }))
}

/// Whether two paths name the same file on disk (not just equal strings)
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        }
    }
}

pub fn mkdir(path: &str) -> Result<Value> {
    let p = crate::paths::expand(path);
    if p.exists() {
        return Err(AppError::coded(
            error_codes::ALREADY_EXISTS,
            "fs.alreadyExists",
            "A file or folder with the same name already exists",
        )
        .into());
    }
    std::fs::create_dir_all(&p)?;
    Ok(json!({ "path": p.display().to_string() }))
}

pub fn rename(from: &str, to: &str) -> Result<Value> {
    let (a, b) = (crate::paths::expand(from), crate::paths::expand(to));
    // On case-insensitive file systems (Windows, macOS) readme.md -> README.md finds "itself" at the target
    if b.exists() && !same_file(&a, &b) {
        return Err(AppError::coded(
            error_codes::ALREADY_EXISTS,
            "fs.targetAlreadyExists",
            format!("Target already exists: {}", b.display()),
        )
        .param("path", b.display().to_string())
        .into());
    }
    std::fs::rename(&a, &b)?;
    Ok(json!({ "path": b.display().to_string() }))
}

fn is_symlink_or_reparse(m: &std::fs::Metadata) -> bool {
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

fn clear_readonly(p: &Path, m: &std::fs::Metadata) {
    let mut perms = m.permissions();
    if perms.readonly() {
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(p, perms);
    }
}

fn refuse_protected_dir(p: &Path) -> Result<()> {
    let canon = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if p.parent().is_none() || canon.parent().is_none() {
        return Err(AppError::forbidden(
            "fs.cannotDeleteRootOrHome",
            "Cannot delete system root or home directory",
        )
        .into());
    }
    if let Some(home) = dirs::home_dir() {
        if home.canonicalize().unwrap_or(home) == canon {
            return Err(AppError::forbidden(
                "fs.cannotDeleteRootOrHome",
                "Cannot delete system root or home directory",
            )
            .into());
        }
    }
    let paths_home = crate::paths::home();
    if paths_home.canonicalize().unwrap_or(paths_home) == canon {
        return Err(AppError::forbidden(
            "fs.cannotDeleteRootOrHome",
            "Cannot delete system root or home directory",
        )
        .into());
    }
    let yi_dir = crate::paths::base_dir();
    if yi_dir.canonicalize().unwrap_or(yi_dir) == canon {
        return Err(AppError::forbidden(
            "fs.cannotDeleteDataDir",
            "Cannot delete the Yi Console data directory",
        )
        .into());
    }
    Ok(())
}

fn remove_dir_all_safe(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(m) = std::fs::symlink_metadata(dir) {
                if !is_symlink_or_reparse(&m) {
                    clear_readonly(dir, &m);
                }
            }
            let mut stack = vec![dir.to_path_buf()];
            while let Some(cur) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&cur) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let ep = entry.path();
                    let Ok(em) = std::fs::symlink_metadata(&ep) else {
                        continue;
                    };
                    if is_symlink_or_reparse(&em) {
                        continue;
                    }
                    clear_readonly(&ep, &em);
                    if em.is_dir() {
                        stack.push(ep);
                    }
                }
            }
            std::fs::remove_dir_all(dir)
        }
        Err(e) => Err(e),
    }
}

/// Delete a file, symlink, empty folder, or (when `recursive` is true) a folder and all of its contents
pub fn delete(path: &str, recursive: bool) -> Result<Value> {
    let p = crate::paths::expand(path);
    let m = std::fs::symlink_metadata(&p).map_err(|e| map_not_found(&p, e))?;
    if is_symlink_or_reparse(&m) {
        std::fs::remove_file(&p).or_else(|_| std::fs::remove_dir(&p))?;
        return Ok(Value::Null);
    }
    if m.is_dir() {
        refuse_protected_dir(&p)?;
        if recursive {
            remove_dir_all_safe(&p)?;
        } else {
            if std::fs::read_dir(&p)?.next().is_some() {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "fs.dirNotEmpty",
                    "Directory is not empty; delete its contents first",
                )
                .into());
            }
            std::fs::remove_dir(&p)?;
        }
    } else {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                clear_readonly(&p, &m);
                std::fs::remove_file(&p)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Value::Null)
}
