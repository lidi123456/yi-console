//! Desktop self-update (tauri-plugin-updater): `latest.json` from the latest GitHub release (endpoint and public key in tauri.conf.json).
//! The frontend (app/src/update.ts) calls `update_check`, then `update_download` (which downloads with `update-progress` events,
//! verifies the signature and persists the package to the app cache directory), and finally `update_install` after the user explicitly
//! confirms. Every cached read re-verifies the minisign signature via `Update::verify` before trusting or installing the payload.
//! On Windows the NSIS installer (passive mode) takes over: the app exits and the installer relaunches it.
//! The local yi-agentd runs from ~/.yi-console/bin, not the install directory, so the installer can replace the bundled copy;
//! after the restart ClientHub sees the version mismatch and upgrades the daemon as usual.

use crate::HubCallError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use tauri::async_runtime::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};
use yi_client::ErrorDetail;

const PAYLOAD_FILE: &str = "payload.bin";
const PAYLOAD_TMP_FILE: &str = "payload.bin.tmp";
const META_FILE: &str = "meta.json";
const META_TMP_FILE: &str = "meta.json.tmp";

/// The update found by the last check, downloaded by `update_download` and installed by `update_install`;
/// the lock also prevents concurrent download/install operations.
#[derive(Default)]
pub struct Pending(Mutex<Option<Update>>);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CacheMeta {
    version: String,
    target: String,
    signature: String,
    sha256: String,
    size: u64,
}

/// Linux installs only update in place as an AppImage (the updater overwrites $APPIMAGE); .deb / .rpm installs get a download link instead
fn installable() -> bool {
    !cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some()
}

fn cache_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_cache_dir()
        .or_else(|_| app.path().app_data_dir().map(|d| d.join("cache")))
        .ok()
        .map(|d| d.join("update"))
}

fn hex_digest(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex_digest(&h.finalize())
}

fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(dst);
            fs::rename(src, dst)
        }
    }
}

fn clear_cache(dir: &Path) {
    for name in [META_FILE, META_TMP_FILE, PAYLOAD_FILE, PAYLOAD_TMP_FILE] {
        let _ = fs::remove_file(dir.join(name));
    }
}

fn save_cache(dir: &Path, meta: &CacheMeta, bytes: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    // Remove old metadata first so a crash mid-write cannot leave stale metadata matching new bytes
    let _ = fs::remove_file(dir.join(META_FILE));

    let payload_tmp = dir.join(PAYLOAD_TMP_FILE);
    let payload_dst = dir.join(PAYLOAD_FILE);
    {
        let mut f = File::create(&payload_tmp)?;
        f.write_all(bytes)?;
        let _ = f.sync_all();
    }
    if let Err(e) = replace_file(&payload_tmp, &payload_dst) {
        let _ = fs::remove_file(&payload_tmp);
        return Err(e);
    }

    let meta_bytes = serde_json::to_vec(meta)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let meta_tmp = dir.join(META_TMP_FILE);
    let meta_dst = dir.join(META_FILE);
    {
        let mut f = File::create(&meta_tmp)?;
        f.write_all(&meta_bytes)?;
        let _ = f.sync_all();
    }
    if let Err(e) = replace_file(&meta_tmp, &meta_dst) {
        let _ = fs::remove_file(&meta_tmp);
        return Err(e);
    }
    Ok(())
}

fn read_matching_meta(dir: &Path, version: &str, target: &str, signature: &str) -> Option<CacheMeta> {
    let raw = fs::read(dir.join(META_FILE)).ok()?;
    let meta: CacheMeta = serde_json::from_slice(&raw).ok()?;
    if meta.version == version && meta.target == target && meta.signature == signature {
        Some(meta)
    } else {
        None
    }
}

fn read_valid_cache(dir: &Path, version: &str, target: &str, signature: &str) -> Option<Vec<u8>> {
    let meta = read_matching_meta(dir, version, target, signature)?;
    let bytes = fs::read(dir.join(PAYLOAD_FILE)).ok()?;
    if bytes.len() as u64 != meta.size {
        return None;
    }
    if sha256_bytes(&bytes) != meta.sha256 {
        return None;
    }
    Some(bytes)
}

fn read_valid_cache_verified<F>(
    dir: &Path,
    version: &str,
    target: &str,
    signature: &str,
    verify: F,
) -> Option<Vec<u8>>
where
    F: FnOnce(&[u8]) -> bool,
{
    let bytes = read_valid_cache(dir, version, target, signature)?;
    if !verify(&bytes) {
        return None;
    }
    Some(bytes)
}

/// Read the cached payload and re-verify its minisign signature (and signed version) against the bundled pubkey.
fn read_verified_cache(dir: &Path, update: &Update) -> Option<Vec<u8>> {
    read_valid_cache_verified(dir, &update.version, &update.target, &update.signature, |bytes| {
        update.verify(bytes).is_ok()
    })
}

/// `{current, installable, downloaded, update: null | {version, notes, date}}`
#[tauri::command]
pub async fn update_check(app: AppHandle, pending: State<'_, Pending>) -> Result<Value, HubCallError> {
    let current = app.package_info().version.to_string();
    let found = app
        .updater()
        .map_err(|e| HubCallError::from(format!("{e}")))?
        .check()
        .await
        .map_err(|e| {
            HubCallError::with_detail(
                ErrorDetail::new("updater.checkFailed").param("cause", e.to_string()),
                format!("Failed to check for updates: {e}"),
            )
        })?;
    let info = found.as_ref().map(|u| {
        json!({
            "version": u.version,
            "notes": u.body,
            "date": u.date.map(|d| d.unix_timestamp() * 1000),
        })
    });
    let mut slot = pending
        .0
        .try_lock()
        .map_err(|_| HubCallError::coded("updater.alreadyInstalling", "An update is already in progress"))?;

    let can_install = installable();
    let downloaded = if let Some(dir) = cache_dir(&app) {
        if let Some(u) = found.as_ref().filter(|_| can_install) {
            let check_update = u.clone();
            tauri::async_runtime::spawn_blocking(move || {
                if read_verified_cache(&dir, &check_update).is_some() {
                    true
                } else {
                    clear_cache(&dir);
                    false
                }
            })
            .await
            .unwrap_or(false)
        } else {
            let _ = tauri::async_runtime::spawn_blocking(move || clear_cache(&dir)).await;
            false
        }
    } else {
        false
    };

    *slot = found;
    Ok(json!({
        "current": current,
        "installable": can_install,
        "downloaded": downloaded,
        "update": info,
    }))
}

/// Download (progress as `update-progress` {got, total}), verify the signature, and persist to the update cache.
#[tauri::command]
pub async fn update_download(app: AppHandle, pending: State<'_, Pending>) -> Result<(), HubCallError> {
    if !installable() {
        return Err(HubCallError::coded(
            "updater.installUnsupported",
            "Auto-update is not supported for this installation type; download the new version from the Releases page",
        ));
    }
    let slot = pending
        .0
        .try_lock()
        .map_err(|_| HubCallError::coded("updater.alreadyInstalling", "An update is already in progress"))?;
    let Some(update) = slot.as_ref() else {
        return Err(HubCallError::coded(
            "updater.noPendingUpdate",
            "No update available to install; check for updates first",
        ));
    };
    let Some(dir) = cache_dir(&app) else {
        return Err(HubCallError::with_detail(
            ErrorDetail::new("updater.downloadFailed").param("cause", "Unable to resolve update cache directory"),
            "Download failed: unable to resolve update cache directory",
        ));
    };

    // Fast path: reuse an already signature-verified cached payload for this exact release
    let check_dir = dir.clone();
    let check_update = update.clone();
    let already_cached = tauri::async_runtime::spawn_blocking(move || {
        if read_verified_cache(&check_dir, &check_update).is_some() {
            true
        } else {
            clear_cache(&check_dir);
            false
        }
    })
    .await
    .unwrap_or(false);
    if already_cached {
        return Ok(());
    }

    let h = app.clone();
    let mut got: u64 = 0;
    let mut last: u64 = 0;
    let bytes = update
        .download(
            move |chunk, total| {
                got += chunk as u64;
                // About every 256 KB, plus the last chunk
                if got - last >= 256 * 1024 || total.is_some_and(|t| got >= t) {
                    last = got;
                    let _ = h.emit("update-progress", json!({ "got": got, "total": total }));
                }
            },
            || {},
        )
        .await
        .map_err(|e| {
            HubCallError::with_detail(
                ErrorDetail::new("updater.downloadFailed").param("cause", e.to_string()),
                format!("Download failed: {e}"),
            )
        })?;

    let meta = CacheMeta {
        version: update.version.clone(),
        target: update.target.clone(),
        signature: update.signature.clone(),
        sha256: String::new(),
        size: bytes.len() as u64,
    };
    tauri::async_runtime::spawn_blocking(move || -> std::io::Result<()> {
        let mut meta = meta;
        meta.sha256 = sha256_bytes(&bytes);
        if let Err(e) = save_cache(&dir, &meta, &bytes) {
            clear_cache(&dir);
            return Err(e);
        }
        Ok(())
    })
    .await
    .map_err(|e| {
        HubCallError::with_detail(
            ErrorDetail::new("updater.downloadFailed").param("cause", e.to_string()),
            format!("Download failed: {e}"),
        )
    })?
    .map_err(|e| {
        HubCallError::with_detail(
            ErrorDetail::new("updater.downloadFailed").param("cause", e.to_string()),
            format!("Download failed: {e}"),
        )
    })?;

    Ok(())
}

/// Re-verify minisign signature and install the previously downloaded update from cache, then restart. Only returns on failure.
#[tauri::command]
pub async fn update_install(app: AppHandle, pending: State<'_, Pending>) -> Result<(), HubCallError> {
    if !installable() {
        return Err(HubCallError::coded(
            "updater.installUnsupported",
            "Auto-update is not supported for this installation type; download the new version from the Releases page",
        ));
    }
    let slot = pending
        .0
        .try_lock()
        .map_err(|_| HubCallError::coded("updater.alreadyInstalling", "An update is already in progress"))?;
    let Some(update) = slot.as_ref() else {
        return Err(HubCallError::coded(
            "updater.noPendingUpdate",
            "No update available to install; check for updates first",
        ));
    };
    let Some(dir) = cache_dir(&app) else {
        return Err(HubCallError::coded(
            "updater.notDownloaded",
            "Update package is not downloaded or cache expired; please download again",
        ));
    };

    let check_update = update.clone();
    let bytes = tauri::async_runtime::spawn_blocking(move || {
        match read_verified_cache(&dir, &check_update) {
            Some(bytes) => Some(bytes),
            None => {
                clear_cache(&dir);
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        HubCallError::coded(
            "updater.notDownloaded",
            "Update package is not downloaded or cache expired; please download again",
        )
    })?;

    update.install(&bytes).map_err(|e| {
        HubCallError::with_detail(
            ErrorDetail::new("updater.installFailed").param("cause", e.to_string()),
            format!("Failed to install update: {e}"),
        )
    })?;
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_cache_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("yi-updater-test-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_verify_and_read_cache_roundtrip() {
        let dir = temp_cache_dir("roundtrip");
        let payload = b"fake-signed-installer-payload".to_vec();
        let meta = CacheMeta {
            version: "0.11.0".into(),
            target: "windows-x86_64".into(),
            signature: "sig-abc".into(),
            sha256: sha256_bytes(&payload),
            size: payload.len() as u64,
        };

        save_cache(&dir, &meta, &payload).unwrap();
        assert_eq!(
            read_valid_cache_verified(&dir, "0.11.0", "windows-x86_64", "sig-abc", |b| b == payload.as_slice()).as_deref(),
            Some(payload.as_slice())
        );

        // Mismatched version, target or signature must reject the cache
        assert!(read_valid_cache(&dir, "0.12.0", "windows-x86_64", "sig-abc").is_none());
        assert!(read_valid_cache(&dir, "0.11.0", "darwin-aarch64", "sig-abc").is_none());
        assert!(read_valid_cache(&dir, "0.11.0", "windows-x86_64", "sig-other").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_payload_is_rejected_and_cleared() {
        let dir = temp_cache_dir("corrupt");
        let payload = b"original-installer-bytes".to_vec();
        let meta = CacheMeta {
            version: "0.11.0".into(),
            target: "linux-x86_64".into(),
            signature: "sig-xyz".into(),
            sha256: sha256_bytes(&payload),
            size: payload.len() as u64,
        };

        save_cache(&dir, &meta, &payload).unwrap();
        fs::write(dir.join(PAYLOAD_FILE), b"tampered-installer-bytes").unwrap();

        assert!(read_valid_cache(&dir, "0.11.0", "linux-x86_64", "sig-xyz").is_none());

        clear_cache(&dir);
        assert!(!dir.join(PAYLOAD_FILE).exists());
        assert!(!dir.join(META_FILE).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forged_payload_and_metadata_are_rejected_by_signature_verifier() {
        let dir = temp_cache_dir("forged-meta");
        let forged = b"attacker-crafted-installer-bytes".to_vec();
        let forged_meta = CacheMeta {
            version: "0.11.0".into(),
            target: "windows-x86_64".into(),
            signature: "sig-abc".into(),
            sha256: sha256_bytes(&forged),
            size: forged.len() as u64,
        };

        // Even if both payload.bin and meta.json sha256/size are replaced together,
        // signature verification rejects the forged payload.
        save_cache(&dir, &forged_meta, &forged).unwrap();
        assert!(read_valid_cache(&dir, "0.11.0", "windows-x86_64", "sig-abc").is_some());
        assert!(read_valid_cache_verified(&dir, "0.11.0", "windows-x86_64", "sig-abc", |_| false).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overwrite_replaces_existing_cached_payload() {
        let dir = temp_cache_dir("overwrite");
        let first = b"first-release".to_vec();
        let meta1 = CacheMeta {
            version: "0.11.0".into(),
            target: "windows-x86_64".into(),
            signature: "sig-1".into(),
            sha256: sha256_bytes(&first),
            size: first.len() as u64,
        };
        save_cache(&dir, &meta1, &first).unwrap();

        let second = b"second-release-longer-payload".to_vec();
        let meta2 = CacheMeta {
            version: "0.12.0".into(),
            target: "windows-x86_64".into(),
            signature: "sig-2".into(),
            sha256: sha256_bytes(&second),
            size: second.len() as u64,
        };
        save_cache(&dir, &meta2, &second).unwrap();

        assert!(read_valid_cache(&dir, "0.11.0", "windows-x86_64", "sig-1").is_none());
        assert_eq!(
            read_valid_cache(&dir, "0.12.0", "windows-x86_64", "sig-2").as_deref(),
            Some(second.as_slice())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
