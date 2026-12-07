//! Official first-party YCP v1.0 connectors and the zero-dependency Python YCP SDK
//! embedded directly into `yi-agentd` (`yi-bots`) so installed desktop builds and
//! remote SSH/Relay daemons ship working Feishu & sandbox connectors out of the box.

use crate::memory_files::write_atomic;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const BUNDLED_DIR_NAME: &str = "bundled-extensions";
const STAMP_FILE: &str = ".bundle-stamp";

const BUNDLED_FILES: &[(&str, &str)] = &[
    (
        "sdks/python/yi_connector.py",
        include_str!("../../../../extensions/sdks/python/yi_connector.py"),
    ),
    (
        "connectors/feishu-bot/manifest.json",
        include_str!("../../../../extensions/connectors/feishu-bot/manifest.json"),
    ),
    (
        "connectors/feishu-bot/main.py",
        include_str!("../../../../extensions/connectors/feishu-bot/main.py"),
    ),
    (
        "connectors/feishu-bot/frame.py",
        include_str!("../../../../extensions/connectors/feishu-bot/frame.py"),
    ),
    (
        "connectors/feishu-personal/manifest.json",
        include_str!("../../../../extensions/connectors/feishu-personal/manifest.json"),
    ),
    (
        "connectors/feishu-personal/main.py",
        include_str!("../../../../extensions/connectors/feishu-personal/main.py"),
    ),
    (
        "connectors/example-echo/manifest.json",
        include_str!("../../../../extensions/connectors/example-echo/manifest.json"),
    ),
    (
        "connectors/example-echo/main.py",
        include_str!("../../../../extensions/connectors/example-echo/main.py"),
    ),
];

fn bundle_stamp() -> &'static str {
    static STAMP: OnceLock<String> = OnceLock::new();
    STAMP.get_or_init(|| {
        let mut h = Sha256::new();
        h.update(b"yi-bundled-extensions-v1\n");
        for (rel, content) in BUNDLED_FILES {
            h.update(rel.as_bytes());
            h.update(b"\0");
            h.update(content.as_bytes());
            h.update(b"\0");
        }
        format!("{:x}", h.finalize())
    })
}

pub fn bundled_root(data_dir: &Path) -> PathBuf {
    data_dir.join(BUNDLED_DIR_NAME)
}

pub fn bundled_connectors_dir(data_dir: &Path) -> PathBuf {
    bundled_root(data_dir).join("connectors")
}

/// Ensure a directory path exists without traversing or creating through symlinks.
fn ensure_safe_dir(base: &Path, rel: &Path) -> std::io::Result<PathBuf> {
    match fs::symlink_metadata(base) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("Refusing symlink or non-directory root: {}", base.display()),
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(base)?;
        }
        Err(e) => return Err(e),
    }

    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("Invalid relative bundled path: {}", rel.display()),
            ));
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        format!("Refusing symlink or non-directory path: {}", cur.display()),
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(cur)
}

fn is_valid_bundled_tree(root: &Path, expected_stamp: &str) -> bool {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return false;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return false;
    }
    let stamp_path = root.join(STAMP_FILE);
    let Ok(stamp_meta) = fs::symlink_metadata(&stamp_path) else {
        return false;
    };
    if stamp_meta.file_type().is_symlink() || !stamp_meta.is_file() {
        return false;
    }
    let Ok(stamp) = fs::read_to_string(&stamp_path) else {
        return false;
    };
    if stamp.trim() != expected_stamp {
        return false;
    }
    for (rel, _) in BUNDLED_FILES {
        let mut cur = root.to_path_buf();
        let rel_path = Path::new(rel);
        if let Some(parent) = rel_path.parent() {
            for comp in parent.components() {
                let Component::Normal(seg) = comp else {
                    return false;
                };
                cur.push(seg);
                let Ok(dir_meta) = fs::symlink_metadata(&cur) else {
                    return false;
                };
                if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                    return false;
                }
            }
        }
        let p = root.join(rel_path);
        let Ok(meta) = fs::symlink_metadata(&p) else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return false;
        }
    }
    true
}

/// Materialize or refresh the embedded first-party connectors and Python YCP SDK
/// under `<data_dir>/bundled-extensions/`.
///
/// User-installed connectors under `<data_dir>/extensions/connectors/` are never touched
/// and always take precedence during manifest discovery.
pub fn ensure_bundled_extensions(data_dir: &Path) -> Option<PathBuf> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());

    let root = bundled_root(data_dir);
    let stamp = bundle_stamp();
    if is_valid_bundled_tree(&root, stamp) {
        return Some(root.join("connectors"));
    }

    if let Err(e) = materialize_bundled(data_dir, &root, stamp) {
        eprintln!("[yi-bots] failed to materialize bundled extensions under {}: {e}", root.display());
        return None;
    }
    Some(root.join("connectors"))
}

fn materialize_bundled(data_dir: &Path, root: &Path, stamp: &str) -> anyhow::Result<()> {
    ensure_safe_dir(data_dir, Path::new(BUNDLED_DIR_NAME))?;
    for (rel, content) in BUNDLED_FILES {
        let rel_path = Path::new(rel);
        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_safe_dir(root, parent)?;
            }
        }
        let target = root.join(rel_path);
        write_atomic(&target, content, false)?;
    }
    write_atomic(&root.join(STAMP_FILE), stamp, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ycp::discover_local_manifests;
    use serde_json::json;

    #[test]
    fn ensure_bundled_extensions_materializes_connectors_and_respects_user_override() {
        let tmp = tempfile::tempdir().unwrap();
        let connectors_dir = ensure_bundled_extensions(tmp.path()).expect("bundled dir materialized");

        // Verify all expected bundled files and Python SDK layout (`parents[2]/sdks/python`).
        let feishu_main = connectors_dir.join("feishu-bot").join("main.py");
        assert!(feishu_main.is_file());
        let resolved_sdk = feishu_main
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("sdks")
            .join("python")
            .join("yi_connector.py");
        assert!(resolved_sdk.is_file(), "Python SDK must resolve via parents[2]/sdks/python");

        // Verify self-healing when a bundled file is removed.
        fs::remove_file(&feishu_main).unwrap();
        assert!(!feishu_main.exists());
        ensure_bundled_extensions(tmp.path()).expect("bundled dir re-materialized");
        assert!(feishu_main.is_file());

        // Verify manifest discovery finds all three first-party connectors from bundled-extensions.
        let found = discover_local_manifests(tmp.path(), None);
        for id in ["feishu-bot", "feishu-personal", "example-echo"] {
            let m = found
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("bundled connector `{id}` must be discovered"));
            assert_eq!(
                m.dir,
                connectors_dir.join(id).display().to_string(),
                "bundled connector `{id}` should resolve from bundled-extensions when no user override exists"
            );
        }

        // Verify a user-installed connector under <data_dir>/extensions/connectors overrides the bundled one.
        let user_override = tmp.path().join("extensions").join("connectors").join("feishu-bot");
        fs::create_dir_all(&user_override).unwrap();
        fs::write(
            user_override.join("manifest.json"),
            json!({
                "id": "feishu-bot",
                "name": "Custom User Feishu",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();

        let overridden = discover_local_manifests(tmp.path(), None);
        let feishu = overridden
            .iter()
            .find(|m| m.id == "feishu-bot")
            .expect("feishu-bot manifest present");
        assert_eq!(feishu.name, "Custom User Feishu");
        assert_eq!(feishu.dir, user_override.display().to_string());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_bundled_extensions_rejects_symlink_root() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let data_dir = tmp.path().join("home");
        fs::create_dir_all(&data_dir).unwrap();
        symlink(&outside, data_dir.join(BUNDLED_DIR_NAME)).unwrap();

        assert!(
            ensure_bundled_extensions(&data_dir).is_none(),
            "symlinked bundled-extensions root must be rejected"
        );
        assert!(
            !outside.join(STAMP_FILE).exists(),
            "must never write through a symlinked bundled-extensions directory"
        );
    }
}
