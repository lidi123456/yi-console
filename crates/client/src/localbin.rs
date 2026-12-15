//! Fixed location of the local yi-agentd: `~/.yi-console/bin/yi-agentd` (same as on SSH hosts).
//!
//! We don't run the copy in the installer directly: a resident daemon would lock files in the install directory and make app upgrades fail on Windows;
//! on macOS, running from a DMG or Downloads gives a randomized path, so a registered autostart service wouldn't find it next time.
//! So before each connection the yi-agentd shipped in the installer is synced here, and the daemon, bridge and autostart service all use this copy.

use anyhow::Result;
use flate2::read::GzDecoder;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use yi_proto::{error_codes, AppError};

pub(crate) fn is_gzip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"))
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "yi-agentd.exe"
    } else {
        "yi-agentd"
    }
}

/// Keep in sync with yi-agentd's `paths::base_dir`
pub fn base_dir() -> PathBuf {
    if let Ok(p) = std::env::var("YI_CONSOLE_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".yi-console")
}

pub fn installed_path() -> PathBuf {
    base_dir().join("bin").join(exe_name())
}

/// Sync `bundled` to the fixed location and return that path. Does nothing if the contents are identical.
///
/// A running old daemon is unaffected: on Unix, replacing by rename doesn't affect files already open;
/// on Windows a running exe can't be overwritten but can be renamed, so move it aside as `.old` before placing the new one.
/// The new version only takes effect after the daemon restarts (the UI shows a version mismatch notice).
pub fn sync(bundled: &Path) -> Result<PathBuf> {
    sync_binary_to(bundled, &installed_path())
}

/// Files shipped next to the bundled yi-agentd builds that the local daemon reads from its own bin directory:
/// CuaDriver.app for computer use, only in the macOS installer
const EXTRAS: &[&str] = &["computer-use-macos.tgz"];

/// Sync the extras present in `bundled_dir` next to the installed yi-agentd. Failures only cost the feature that
/// needs the file, so they are logged rather than stopping the connection.
pub fn sync_extras(bundled_dir: &Path) {
    for name in EXTRAS {
        let src = bundled_dir.join(name);
        if src.is_file() {
            if let Err(e) = sync_to(&src, &base_dir().join("bin").join(name)) {
                eprintln!("failed to sync {name}: {e:#}");
            }
        }
    }
}

fn ensure_target_dir(target: &Path) -> Result<()> {
    let dir = target.parent().ok_or_else(|| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "deploy.invalidInstallPath",
            "Invalid yi-agentd install path",
        )
    })?;
    std::fs::create_dir_all(dir).map_err(|e| {
        AppError::i18n(
            "deploy.createDirFailed",
            format!("Failed to create directory {}: {e}", dir.display()),
        )
        .param("path", dir.display().to_string())
        .param("cause", e.to_string())
    })?;
    Ok(())
}

fn finalize_staged(tmp: &Path, target: &Path, old: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    if std::fs::rename(tmp, target).is_err() {
        // Windows: the target is running, move it aside first
        std::fs::rename(target, old).map_err(|e| {
            AppError::busy(
                "deploy.replaceBusy",
                format!("Failed to replace yi-agentd: existing binary is in use ({e})"),
            )
            .param("cause", e.to_string())
        })?;
        std::fs::rename(tmp, target)?;
    }
    Ok(target.to_path_buf())
}

fn sync_binary_to(bundled: &Path, target: &Path) -> Result<PathBuf> {
    if !is_gzip_path(bundled) {
        return sync_to(bundled, target);
    }
    let old = target.with_extension("old");
    // Old file left by the last replacement; can be deleted once its process has exited
    let _ = std::fs::remove_file(&old);
    if same_gzip_content(bundled, target) {
        return Ok(target.to_path_buf());
    }
    ensure_target_dir(target)?;
    let tmp = target.with_extension("new");
    let extract = (|| -> std::io::Result<()> {
        let src = std::fs::File::open(bundled)?;
        let mut dec = GzDecoder::new(BufReader::new(src));
        let mut dst = std::fs::File::create(&tmp)?;
        std::io::copy(&mut dec, &mut dst)?;
        dst.flush()?;
        Ok(())
    })();
    if let Err(e) = extract {
        let _ = std::fs::remove_file(&tmp);
        return Err(AppError::i18n(
            "deploy.copyBinaryFailed",
            format!("Failed to extract yi-agentd to {}: {e}", tmp.display()),
        )
        .param("path", tmp.display().to_string())
        .param("cause", e.to_string())
        .into());
    }
    finalize_staged(&tmp, target, &old)
}

fn sync_to(bundled: &Path, target: &Path) -> Result<PathBuf> {
    let old = target.with_extension("old");
    // Old file left by the last replacement; can be deleted once its process has exited
    let _ = std::fs::remove_file(&old);
    if same_content(bundled, target) {
        return Ok(target.to_path_buf());
    }
    ensure_target_dir(target)?;
    let tmp = target.with_extension("new");
    std::fs::copy(bundled, &tmp).map_err(|e| {
        AppError::i18n(
            "deploy.copyBinaryFailed",
            format!("Failed to copy yi-agentd to {}: {e}", tmp.display()),
        )
        .param("path", tmp.display().to_string())
        .param("cause", e.to_string())
    })?;
    finalize_staged(&tmp, target, &old)
}

fn same_content(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn same_gzip_content(gz_path: &Path, target: &Path) -> bool {
    let (Ok(gz_file), Ok(target_file)) = (std::fs::File::open(gz_path), std::fs::File::open(target)) else {
        return false;
    };
    let mut dec = GzDecoder::new(BufReader::new(gz_file));
    let mut tgt = BufReader::new(target_file);
    let mut buf_a = [0u8; 64 * 1024];
    let mut buf_b = [0u8; 64 * 1024];
    loop {
        let na = match read_full(&mut dec, &mut buf_a) {
            Ok(n) => n,
            Err(_) => return false,
        };
        let nb = match read_full(&mut tgt, &mut buf_b) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if na != nb || buf_a[..na] != buf_b[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn write_gz(path: &Path, data: &[u8]) {
        let f = std::fs::File::create(path).unwrap();
        let mut enc = GzEncoder::new(f, Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap();
    }

    #[test]
    fn copies_then_skips_then_replaces() {
        let d = std::env::temp_dir().join(format!("ah-localbin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("bundled");
        let target = d.join("bin").join("yi-agentd");
        std::fs::write(&src, b"v1").unwrap();
        sync_to(&src, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"v1");
        let m1 = std::fs::metadata(&target).unwrap().modified().unwrap();
        sync_to(&src, &target).unwrap();
        assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), m1);
        std::fs::write(&src, b"v2").unwrap();
        sync_to(&src, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"v2");
        assert!(!target.with_extension("new").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn extracts_gzip_then_skips_then_replaces_and_rejects_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let src_gz = tmp.path().join("yi-agentd-linux-x86_64.gz");
        let target = tmp.path().join("bin").join("yi-agentd");

        write_gz(&src_gz, b"daemon-binary-v1");
        sync_binary_to(&src_gz, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"daemon-binary-v1");
        let m1 = std::fs::metadata(&target).unwrap().modified().unwrap();

        sync_binary_to(&src_gz, &target).unwrap();
        assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), m1);

        write_gz(&src_gz, b"daemon-binary-v2-longer");
        sync_binary_to(&src_gz, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"daemon-binary-v2-longer");
        assert!(!target.with_extension("new").exists());

        // Corrupt gzip archive must fail without clobbering the installed binary or leaving `.new`.
        std::fs::write(&src_gz, b"not-a-valid-gzip-stream").unwrap();
        assert!(sync_binary_to(&src_gz, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"daemon-binary-v2-longer");
        assert!(!target.with_extension("new").exists());
    }
}
