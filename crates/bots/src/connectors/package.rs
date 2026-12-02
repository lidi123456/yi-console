//! Connector packages: a `.yiconnector` file is a zip with `connector.json`, the component (`main`, default `connector.wasm`) and
//! optionally `prompt.md`, `LICENSE`, `README.md`. A plain directory with the same layout installs too (handy for
//! connectors built locally, e.g. by a Bot's task).
//!
//! Installing is two steps so people see what they grant: `stage` reads and checks a package, the frontend shows its
//! capabilities and permissions, then `install` writes it to `<app data>/connectors/<id>/`.

use super::wasm::{check_manifest, read_manifest};
use super::{Manifest, Permissions};
use anyhow::Result;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use yi_proto::{error_codes, AppError};

const MAX_PACKAGE: u64 = 50 << 20;
const MAX_FILES: usize = 200;

/// A package read and checked, not installed yet
#[derive(Clone, Debug)]
pub struct Staged {
    pub manifest: Manifest,
    /// Relative path → content
    pub files: Vec<(String, Vec<u8>)>,
}

impl Staged {
    pub fn main(&self) -> Result<&[u8]> {
        let main = self.manifest.main.clone().unwrap_or_else(|| "connector.wasm".into());
        self.files.iter().find(|(p, _)| *p == main).map(|(_, b)| b.as_slice()).ok_or_else(|| {
            anyhow::Error::from(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.packageMissingFile",
                    format!("Connector package is missing {main}"),
                )
                .param("file", main.as_str()),
            )
        })
    }
}

/// Check connector.json and the component among loose files (relative path → content)
pub fn finish(files: Vec<(String, Vec<u8>)>) -> Result<Staged> {
    let raw = files
        .iter()
        .find(|(p, _)| p == "connector.json")
        .map(|(_, b)| b.clone())
        .ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.packageMissingManifest",
                "Connector package is missing connector.json",
            )
        })?;
    let mut manifest: Manifest = serde_json::from_slice(&raw).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "connector.manifestInvalidJson",
            format!("Invalid connector.json: {e}"),
        )
        .param("cause", e.to_string())
    })?;
    check_manifest(&manifest)?;
    if manifest.prompt.is_none() {
        if let Some((_, p)) = files.iter().find(|(p, _)| p == "prompt.md") {
            manifest.prompt = Some(String::from_utf8_lossy(p).trim().to_string()).filter(|p| !p.is_empty());
        }
    }
    let s = Staged { manifest, files };
    s.main()?;
    Ok(s)
}

/// Read a `.yiconnector` (zip)
pub fn from_zip(bytes: &[u8]) -> Result<Staged> {
    if bytes.len() as u64 > MAX_PACKAGE {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "connector.packageTooLarge",
            "Connector package is too large",
        )
        .into());
    }
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| {
        AppError::coded(
            error_codes::INVALID_PARAMS,
            "connector.invalidZip",
            format!("Invalid connector package (zip): {e}"),
        )
        .param("cause", e.to_string())
    })?;
    if zip.len() > MAX_FILES {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "connector.packageTooManyFiles",
            "Connector package contains too many files",
        )
        .into());
    }
    let mut files = vec![];
    let mut total = 0u64;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        if f.is_dir() {
            continue;
        }
        let Some(name) = f.enclosed_name() else {
            let raw_name = f.name().to_string();
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.packageUnsafePath",
                format!("Connector package contains an unsafe path: {raw_name}"),
            )
            .param("path", raw_name)
            .into());
        };
        let name = name.to_string_lossy().replace('\\', "/");
        total += f.size();
        if total > MAX_PACKAGE {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.packageUnpackedTooLarge",
                "Connector package is too large after unpacking",
            )
            .into());
        }
        let mut buf = vec![];
        f.by_ref().take(MAX_PACKAGE).read_to_end(&mut buf)?;
        files.push((name, buf));
    }
    // A zip made of a folder: strip the single top-level directory
    if !files.iter().any(|(p, _)| p == "connector.json") {
        if let Some((top, _)) = files.iter().find(|(p, _)| p.ends_with("/connector.json") && p.matches('/').count() == 1) {
            let prefix = top.trim_end_matches("connector.json").to_string();
            files = files.into_iter().filter_map(|(p, b)| p.strip_prefix(&prefix).map(|p| (p.to_string(), b))).collect();
        }
    }
    finish(files)
}

/// Read an unpacked connector directory: connector.json, the component, and the optional extras
pub fn from_dir(dir: &Path) -> Result<Staged> {
    let m = read_manifest(dir)?;
    let main = m.main.clone().unwrap_or_else(|| "connector.wasm".into());
    let mut files = vec![("connector.json".to_string(), std::fs::read(dir.join("connector.json"))?)];
    files.push((
        main.clone(),
        std::fs::read(dir.join(&main)).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "connector.packageMissingFile",
                format!("Connector package is missing {main}"),
            )
            .param("file", main.as_str())
        })?,
    ));
    for extra in ["prompt.md", "LICENSE", "README.md"] {
        if let Ok(b) = std::fs::read(dir.join(extra)) {
            files.push((extra.to_string(), b));
        }
    }
    finish(files)
}

/// A file path (package or directory), as given by the frontend
pub fn from_path(path: &Path) -> Result<Staged> {
    if path.is_dir() {
        from_dir(path)
    } else {
        let bytes = std::fs::read(path).map_err(|e| {
            let p = path.display().to_string();
            AppError::coded(
                error_codes::INTERNAL,
                "connector.readFileFailed",
                format!("Failed to read {p}: {e}"),
            )
            .param("path", p)
            .param("cause", e.to_string())
        })?;
        from_zip(&bytes)
    }
}

/// Download a package. Blocking: call from spawn_blocking
pub fn download(url: &str) -> Result<Vec<u8>> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "connector.downloadUnsupportedScheme",
            "Only http(s) URLs are supported",
        )
        .into());
    }
    let mut resp = ureq::get(url).call().map_err(|e| {
        AppError::coded(
            error_codes::INTERNAL,
            "connector.downloadFailed",
            format!("Download failed: {e}"),
        )
        .param("cause", e.to_string())
    })?;
    resp.body_mut().with_config().limit(MAX_PACKAGE).read_to_vec().map_err(|e| {
        anyhow::Error::from(
            AppError::coded(
                error_codes::INTERNAL,
                "connector.downloadFailed",
                format!("Download failed: {e}"),
            )
            .param("cause", e.to_string()),
        )
    })
}

/// Retry short-lived filesystem operations that hit transient file locks (e.g. Windows Defender/indexer)
fn retry_fs<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    const BACKOFFS_MS: &[u64] = &[15, 30, 60, 120, 200];
    for &delay_ms in BACKOFFS_MS {
        match op() {
            Ok(v) => return Ok(v),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(32) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            Err(e) => return Err(e),
        }
    }
    op()
}

/// Installed package awaiting final verification before deleting its backup
#[derive(Debug)]
pub struct PendingInstall {
    pub dest: PathBuf,
    pub backup: Option<PathBuf>,
    tmp: PathBuf,
}

impl PendingInstall {
    /// Commit the upgrade by removing the backed-up previous version
    pub fn commit(self) {
        if let Some(old) = self.backup {
            let _ = retry_fs(|| std::fs::remove_dir_all(&old));
        }
    }

    /// Restore the previous version on failure and remove broken staging/target dirs
    pub fn rollback(self) -> Result<()> {
        let _ = retry_fs(|| std::fs::remove_dir_all(&self.tmp));
        if self.dest.exists() {
            retry_fs(|| std::fs::remove_dir_all(&self.dest))?;
        }
        if let Some(old) = self.backup {
            retry_fs(|| std::fs::rename(&old, &self.dest))?;
        }
        Ok(())
    }
}

static INSTALL_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Unpack staged files into a unique temporary staging directory without disturbing other upgrades
pub fn stage_dir(s: &Staged, connectors: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(connectors)?;
    let seq = INSTALL_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = connectors.join(format!(".{}.new-{}-{seq}", s.manifest.id, std::process::id()));
    let _ = retry_fs(|| std::fs::remove_dir_all(&tmp));
    let write_res: Result<()> = (|| {
        for (rel, bytes) in &s.files {
            let p = tmp.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&p, bytes)?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = retry_fs(|| std::fs::remove_dir_all(&tmp));
        return Err(e);
    }
    Ok(tmp)
}

/// Swap a staged dir into `<connectors>/<id>/`, moving any existing install to a unique backup dir for rollback
pub fn swap_staged(tmp: PathBuf, id: &str, connectors: &Path) -> Result<PendingInstall> {
    let seq = INSTALL_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dest = connectors.join(id);
    let old = connectors.join(format!(".{id}.old-{}-{seq}", std::process::id()));
    let backup = if dest.exists() {
        let _ = retry_fs(|| std::fs::remove_dir_all(&old));
        retry_fs(|| std::fs::rename(&dest, &old))?;
        Some(old)
    } else {
        None
    };
    if let Err(e) = retry_fs(|| std::fs::rename(&tmp, &dest)) {
        if let Some(ref b) = backup {
            let _ = retry_fs(|| std::fs::rename(b, &dest));
        }
        let _ = retry_fs(|| std::fs::remove_dir_all(&tmp));
        return Err(e.into());
    }
    Ok(PendingInstall { dest, backup, tmp })
}

/// Write a staged package to `<plugins>/<id>/`, replacing an installed version
pub fn install(s: &Staged, connectors: &Path) -> Result<PathBuf> {
    let tmp = stage_dir(s, connectors)?;
    let pending = swap_staged(tmp, &s.manifest.id, connectors)?;
    let dest = pending.dest.clone();
    pending.commit();
    Ok(dest)
}

/// What `new` asks for beyond `old`: an upgrade that adds permissions needs a new confirmation
pub fn added(old: &Permissions, new: &Permissions) -> Permissions {
    Permissions {
        net: new.net.iter().filter(|n| !old.net.contains(n)).cloned().collect(),
        exec: new.exec.iter().filter(|n| !old.exec.contains(n)).cloned().collect(),
    }
}

/// Build a `.yiconnector` from staged files (used by tests and connectors built by tasks)
pub fn pack(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in files {
        w.start_file(name.as_str(), opts)?;
        w.write_all(bytes)?;
    }
    Ok(w.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Vec<u8> {
        br#"{"id":"demo","version":"1.0.0","api":"0.1","runtime":"wasm","name":{"zh":"demo","en":"Demo"},"capabilities":["trigger"],"permissions":{"net":["api.example.com"]}}"#.to_vec()
    }

    #[test]
    fn packages_round_trip_and_install() {
        let bytes = pack(&[("connector.json".into(), manifest()), ("connector.wasm".into(), b"\0asm".to_vec()), ("prompt.md".into(), b"Be nice".to_vec())]).unwrap();
        let s = from_zip(&bytes).unwrap();
        assert_eq!(s.manifest.id, "demo");
        assert_eq!(s.manifest.prompt.as_deref(), Some("Be nice"));
        let dir = tempfile::tempdir().unwrap();
        let p = install(&s, dir.path()).unwrap();
        assert!(p.join("connector.wasm").is_file());
        // Upgrading replaces it
        install(&s, dir.path()).unwrap();
        let again = from_dir(&p).unwrap();
        assert_eq!(again.manifest.permissions.net, vec!["api.example.com".to_string()]);
    }

    #[test]
    fn pending_install_rolls_back_previous_version_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let v1_manifest = br#"{"id":"demo","version":"1.0.0","api":"0.1","runtime":"wasm","name":{"zh":"demo","en":"Demo"},"capabilities":["trigger"]}"#.to_vec();
        let v2_manifest = br#"{"id":"demo","version":"2.0.0","api":"0.1","runtime":"wasm","name":{"zh":"demo","en":"Demo"},"capabilities":["trigger"]}"#.to_vec();
        let v1 = from_zip(&pack(&[("connector.json".into(), v1_manifest), ("connector.wasm".into(), b"v1".to_vec())]).unwrap()).unwrap();
        let v2 = from_zip(&pack(&[("connector.json".into(), v2_manifest), ("connector.wasm".into(), b"v2-broken".to_vec())]).unwrap()).unwrap();

        let dest = install(&v1, dir.path()).unwrap();
        assert_eq!(std::fs::read(dest.join("connector.wasm")).unwrap(), b"v1");

        let tmp = stage_dir(&v2, dir.path()).unwrap();
        let pending = swap_staged(tmp, "demo", dir.path()).unwrap();
        assert_eq!(std::fs::read(dest.join("connector.wasm")).unwrap(), b"v2-broken");
        assert!(pending.backup.as_ref().unwrap().exists());

        pending.rollback().unwrap();
        assert_eq!(std::fs::read(dest.join("connector.wasm")).unwrap(), b"v1");
        assert_eq!(from_dir(&dest).unwrap().manifest.version, "1.0.0");
        assert!(!dir.path().join(".demo.old").exists());
        assert!(!dir.path().join(".demo.new").exists());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".demo.old") || n.starts_with(".demo.new"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn bad_packages_are_refused() {
        assert!(from_zip(b"not a zip").is_err());
        let no_main = pack(&[("connector.json".into(), manifest())]).unwrap();
        assert!(from_zip(&no_main).unwrap_err().to_string().contains("connector.wasm"));
        // A folder zipped as a whole still works
        let nested = pack(&[("demo/connector.json".into(), manifest()), ("demo/connector.wasm".into(), b"\0asm".to_vec())]).unwrap();
        assert_eq!(from_zip(&nested).unwrap().manifest.id, "demo");
        let node = br#"{"id":"n","version":"1","api":"0.1","runtime":"node","name":{},"capabilities":[]}"#.to_vec();
        let p = pack(&[("connector.json".into(), node), ("connector.wasm".into(), vec![])]).unwrap();
        assert!(from_zip(&p).unwrap_err().to_string().contains("Node"));
    }

    #[test]
    fn added_permissions() {
        let old = Permissions { net: vec!["a.com".into()], exec: vec![] };
        let new = Permissions { net: vec!["a.com".into(), "b.com".into()], exec: vec!["gh".into()] };
        let a = added(&old, &new);
        assert_eq!(a.net, vec!["b.com".to_string()]);
        assert_eq!(a.exec, vec!["gh".to_string()]);
        assert!(added(&new, &old).net.is_empty());
    }
}
