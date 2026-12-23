//! Official first-party YCP v1.0 connectors and the zero-dependency Python YCP SDK
//! embedded directly into `yi-agentd` (`yi-bots`) so installed desktop builds and
//! remote SSH/Relay daemons ship working official connectors out of the box.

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
        "sdks/python/yi_mcp_bridge.py",
        include_str!("../../../../extensions/sdks/python/yi_mcp_bridge.py"),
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
        "connectors/feishu-bot/ws_client.py",
        include_str!("../../../../extensions/connectors/feishu-bot/ws_client.py"),
    ),
    (
        "connectors/feishu-bot/client.py",
        include_str!("../../../../extensions/connectors/feishu-bot/client.py"),
    ),
    (
        "connectors/feishu-bot/scopes.py",
        include_str!("../../../../extensions/connectors/feishu-bot/scopes.py"),
    ),
    (
        "connectors/feishu-bot/token_store.py",
        include_str!("../../../../extensions/connectors/feishu-bot/token_store.py"),
    ),
    (
        "connectors/feishu-bot/auth.py",
        include_str!("../../../../extensions/connectors/feishu-bot/auth.py"),
    ),
    (
        "connectors/feishu-bot/streaming.py",
        include_str!("../../../../extensions/connectors/feishu-bot/streaming.py"),
    ),
    (
        "connectors/feishu-bot/messaging.py",
        include_str!("../../../../extensions/connectors/feishu-bot/messaging.py"),
    ),
    (
        "connectors/feishu-bot/media.py",
        include_str!("../../../../extensions/connectors/feishu-bot/media.py"),
    ),
    (
        "connectors/feishu-bot/tools_common.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_common.py"),
    ),
    (
        "connectors/feishu-bot/tools_im.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_im.py"),
    ),
    (
        "connectors/feishu-bot/tools_docs.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_docs.py"),
    ),
    (
        "connectors/feishu-bot/tools_drive_wiki.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_drive_wiki.py"),
    ),
    (
        "connectors/feishu-bot/tools_bitable.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_bitable.py"),
    ),
    (
        "connectors/feishu-bot/tools_sheets.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_sheets.py"),
    ),
    (
        "connectors/feishu-bot/tools_calendar.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_calendar.py"),
    ),
    (
        "connectors/feishu-bot/tools_task.py",
        include_str!("../../../../extensions/connectors/feishu-bot/tools_task.py"),
    ),
    (
        "connectors/example-echo/manifest.json",
        include_str!("../../../../extensions/connectors/example-echo/manifest.json"),
    ),
    (
        "connectors/example-echo/main.py",
        include_str!("../../../../extensions/connectors/example-echo/main.py"),
    ),
    (
        "connectors/webhook/manifest.json",
        include_str!("../../../../extensions/connectors/webhook/manifest.json"),
    ),
    (
        "connectors/webhook/main.py",
        include_str!("../../../../extensions/connectors/webhook/main.py"),
    ),
    (
        "connectors/email/manifest.json",
        include_str!("../../../../extensions/connectors/email/manifest.json"),
    ),
    (
        "connectors/email/main.py",
        include_str!("../../../../extensions/connectors/email/main.py"),
    ),
    (
        "connectors/email/ntlm.py",
        include_str!("../../../../extensions/connectors/email/ntlm.py"),
    ),
    (
        "connectors/email/ews.py",
        include_str!("../../../../extensions/connectors/email/ews.py"),
    ),
    (
        "connectors/email/autodiscover.py",
        include_str!("../../../../extensions/connectors/email/autodiscover.py"),
    ),
    (
        "connectors/gitlab/manifest.json",
        include_str!("../../../../extensions/connectors/gitlab/manifest.json"),
    ),
    (
        "connectors/gitlab/main.py",
        include_str!("../../../../extensions/connectors/gitlab/main.py"),
    ),
    (
        "connectors/jira/manifest.json",
        include_str!("../../../../extensions/connectors/jira/manifest.json"),
    ),
    (
        "connectors/jira/main.py",
        include_str!("../../../../extensions/connectors/jira/main.py"),
    ),
    (
        "connectors/wechat-ilink/manifest.json",
        include_str!("../../../../extensions/connectors/wechat-ilink/manifest.json"),
    ),
    (
        "connectors/wechat-ilink/main.py",
        include_str!("../../../../extensions/connectors/wechat-ilink/main.py"),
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

/// Ensure `data_dir` itself exists as a directory, allowing `data_dir` to be a symlink
/// pointing to a real directory (e.g. `~/.yi-console` symlinked to another drive).
fn ensure_data_dir(data_dir: &Path) -> std::io::Result<()> {
    match fs::metadata(data_dir) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("Refusing non-directory data_dir: {}", data_dir.display()),
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match fs::create_dir_all(data_dir) {
                Ok(()) => {}
                Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {}
                Err(ce) => return Err(ce),
            }
            let meta = fs::metadata(data_dir)?;
            if !meta.is_dir() {
                return Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!("Refusing non-directory data_dir: {}", data_dir.display()),
                ));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Ensure every relative directory segment under `base` exists as a non-symlink directory,
/// safely handling concurrent `AlreadyExists` creation races across processes.
fn ensure_safe_dir(base: &Path, rel: &Path, allow_base_symlink: bool) -> std::io::Result<PathBuf> {
    if allow_base_symlink {
        ensure_data_dir(base)?;
    } else {
        match fs::symlink_metadata(base) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        format!("Refusing symlink or non-directory root: {}", base.display()),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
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
            Err(e) if e.kind() == ErrorKind::NotFound => match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&cur)?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(std::io::Error::new(
                            ErrorKind::PermissionDenied,
                            format!("Refusing symlink or non-directory path: {}", cur.display()),
                        ));
                    }
                }
                Err(ce) => return Err(ce),
            },
            Err(e) => return Err(e),
        }
    }
    Ok(cur)
}

fn is_expected_connector_dir(name: &str) -> bool {
    BUNDLED_FILES.iter().any(|(rel, _)| {
        rel.strip_prefix("connectors/")
            .and_then(|rest| rest.split('/').next())
            == Some(name)
    })
}

fn is_expected_connector_file(connector_dir_name: &str, file_name: &str) -> bool {
    let prefix = format!("connectors/{connector_dir_name}/");
    BUNDLED_FILES.iter().any(|(rel, _)| {
        rel.strip_prefix(&prefix)
            .is_some_and(|rest| rest == file_name)
    })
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
    let connectors_dir = root.join("connectors");
    let Ok(rd) = fs::read_dir(&connectors_dir) else {
        return false;
    };
    for entry in rd {
        let Ok(entry) = entry else {
            return false;
        };
        let fname = entry.file_name();
        let name = fname.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if !is_expected_connector_dir(&name) {
            return false;
        }
        // Check inside each bundled connector directory for stale files left over from older bundles.
        let sub_dir = entry.path();
        let Ok(sub_rd) = fs::read_dir(&sub_dir) else {
            return false;
        };
        for sub_ent in sub_rd {
            let Ok(sub_ent) = sub_ent else {
                return false;
            };
            let sub_fname = sub_ent.file_name();
            let sub_name = sub_fname.to_string_lossy();
            if sub_name.starts_with('.') || sub_name == "__pycache__" {
                continue;
            }
            if !is_expected_connector_file(&name, &sub_name) {
                return false;
            }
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

fn prune_stale_bundled_connectors(connectors_dir: &Path) {
    let rd = match fs::read_dir(connectors_dir) {
        Ok(rd) => rd,
        Err(e) => {
            eprintln!(
                "[yi-bots] failed to read bundled connectors dir {} for pruning: {e}",
                connectors_dir.display()
            );
            return;
        }
    };
    for entry in rd {
        let entry = match entry {
            Ok(ent) => ent,
            Err(e) => {
                eprintln!(
                    "[yi-bots] failed to inspect entry under {}: {e}",
                    connectors_dir.display()
                );
                continue;
            }
        };
        let fname = entry.file_name();
        let name = fname.to_string_lossy();
        if name.starts_with('.') || is_expected_connector_dir(&name) {
            continue;
        }
        let p = entry.path();
        match fs::symlink_metadata(&p) {
            Ok(meta) => {
                let res = if meta.file_type().is_symlink() {
                    fs::remove_file(&p).or_else(|_| fs::remove_dir(&p))
                } else if meta.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
                if let Err(e) = res {
                    eprintln!(
                        "[yi-bots] failed to prune stale bundled entry {}: {e}",
                        p.display()
                    );
                }
            }
            Err(e) => {
                eprintln!(
                    "[yi-bots] failed to stat stale bundled entry {}: {e}",
                    p.display()
                );
            }
        }
    }
}

fn prune_stale_bundled_files(connectors_dir: &Path) {
    let Ok(rd) = fs::read_dir(connectors_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let dir_fname = entry.file_name();
        let dir_name = dir_fname.to_string_lossy();
        if dir_name.starts_with('.') || !is_expected_connector_dir(&dir_name) {
            continue;
        }
        let sub_dir = entry.path();
        let Ok(sub_meta) = fs::symlink_metadata(&sub_dir) else {
            continue;
        };
        if sub_meta.file_type().is_symlink() || !sub_meta.is_dir() {
            continue;
        }
        let Ok(sub_rd) = fs::read_dir(&sub_dir) else {
            continue;
        };
        for sub_ent in sub_rd.flatten() {
            let fname = sub_ent.file_name();
            let name = fname.to_string_lossy();
            if name.starts_with('.') || is_expected_connector_file(&dir_name, &name) {
                continue;
            }
            let p = sub_ent.path();
            if let Ok(meta) = fs::symlink_metadata(&p) {
                let res = if meta.file_type().is_symlink() {
                    fs::remove_file(&p).or_else(|_| fs::remove_dir(&p))
                } else if meta.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
                if let Err(e) = res {
                    eprintln!(
                        "[yi-bots] failed to prune stale bundled file {}: {e}",
                        p.display()
                    );
                }
            }
        }
    }
}

fn materialize_bundled(data_dir: &Path, root: &Path, stamp: &str) -> anyhow::Result<()> {
    ensure_safe_dir(data_dir, Path::new(BUNDLED_DIR_NAME), true)?;
    // Prune stale or mismatched-case connector directories BEFORE writing BUNDLED_FILES so
    // case-insensitive filesystems (Windows/macOS) never delete freshly materialized connectors.
    let connectors_dir = ensure_safe_dir(root, Path::new("connectors"), false)?;
    prune_stale_bundled_connectors(&connectors_dir);
    prune_stale_bundled_files(&connectors_dir);

    for (rel, content) in BUNDLED_FILES {
        let rel_path = Path::new(rel);
        if let Some(parent) = rel_path.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_safe_dir(root, parent, false)?;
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
    use crate::ycp::discover_manifests_in_roots;
    use serde_json::json;

    #[test]
    fn ensure_bundled_extensions_materializes_connectors_and_respects_user_override() {
        let tmp = tempfile::tempdir().unwrap();

        // Simulate a stale previously-bundled connector (e.g. removed `feishu-personal`) from an older daemon.
        let stale_dir = bundled_connectors_dir(tmp.path()).join("feishu-personal");
        fs::create_dir_all(&stale_dir).unwrap();
        fs::write(
            stale_dir.join("manifest.json"),
            json!({ "id": "feishu-personal", "name": "Stale Personal", "command": ["python3", "main.py"] }).to_string(),
        )
        .unwrap();
        fs::write(bundled_root(tmp.path()).join(STAMP_FILE), "stale-stamp").unwrap();

        let connectors_dir = ensure_bundled_extensions(tmp.path()).expect("bundled dir materialized");
        assert!(!stale_dir.exists(), "removed bundled connector directories must be pruned on refresh");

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
        let resolved_bridge = resolved_sdk.with_file_name("yi_mcp_bridge.py");
        assert!(resolved_bridge.is_file(), "Python MCP bridge SDK must materialize alongside yi_connector.py");

        // Verify self-healing when a bundled file is removed.
        fs::remove_file(&feishu_main).unwrap();
        assert!(!feishu_main.exists());
        ensure_bundled_extensions(tmp.path()).expect("bundled dir re-materialized");
        assert!(feishu_main.is_file());

        // Verify manifest discovery finds the bundled connectors from bundled-extensions
        // using explicit roots so the test is independent of process CWD.
        let user_ext_dir = tmp.path().join("extensions").join("connectors");
        let found = discover_manifests_in_roots(vec![user_ext_dir.clone(), connectors_dir.clone()]);
        assert!(
            !found.iter().any(|m| m.id == "feishu-personal"),
            "feishu-personal must not be bundled or discovered"
        );
        for id in [
            "feishu-bot",
            "example-echo",
            "webhook",
            "email",
            "gitlab",
            "jira",
            "wechat-ilink",
        ] {
            let m = found
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("bundled connector `{id}` must be discovered"));
            assert_eq!(
                m.dir,
                connectors_dir.join(id).display().to_string(),
                "bundled connector `{id}` should resolve from bundled-extensions when no user override exists"
            );
            assert!(
                connectors_dir.join(id).join("main.py").is_file(),
                "bundled connector `{id}` must materialize main.py"
            );
        }
        for helper in ["ntlm.py", "ews.py", "autodiscover.py"] {
            assert!(
                connectors_dir.join("email").join(helper).is_file(),
                "bundled email connector must materialize {helper}"
            );
        }

        // Verify a user-installed connector under <data_dir>/extensions/connectors overrides the bundled one.
        let user_override = user_ext_dir.join("feishu-bot");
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

        let overridden = discover_manifests_in_roots(vec![user_ext_dir, connectors_dir]);
        let feishu = overridden
            .iter()
            .find(|m| m.id == "feishu-bot")
            .expect("feishu-bot manifest present");
        assert_eq!(feishu.name, "Custom User Feishu");
        assert_eq!(feishu.dir, user_override.display().to_string());
    }

    #[test]
    fn ensure_bundled_extensions_prunes_mismatched_case_dir_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let wrong_case_dir = bundled_connectors_dir(tmp.path()).join("Feishu-Bot");
        fs::create_dir_all(&wrong_case_dir).unwrap();
        fs::write(wrong_case_dir.join("manifest.json"), r#"{"id":"feishu-bot","name":"Stale"}"#).unwrap();
        fs::write(bundled_root(tmp.path()).join(STAMP_FILE), "stale-stamp").unwrap();

        let connectors_dir = ensure_bundled_extensions(tmp.path()).expect("bundled dir materialized");
        assert!(
            connectors_dir.join("feishu-bot").join("main.py").is_file(),
            "feishu-bot must exist after pruning mismatched-case directory before writing"
        );
        assert!(
            is_valid_bundled_tree(&bundled_root(tmp.path()), bundle_stamp()),
            "bundled tree must be valid with exact lowercase connector directory names"
        );
        let found = discover_manifests_in_roots(vec![connectors_dir]);
        assert!(found.iter().any(|m| m.id == "feishu-bot"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_bundled_extensions_allows_symlinked_data_dir() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let real_home = tmp.path().join("real-home");
        fs::create_dir_all(&real_home).unwrap();
        let linked_home = tmp.path().join("linked-home");
        symlink(&real_home, &linked_home).unwrap();

        let connectors_dir =
            ensure_bundled_extensions(&linked_home).expect("symlinked data_dir pointing to real dir must succeed");
        assert!(connectors_dir.join("feishu-bot").join("main.py").is_file());
        assert!(real_home
            .join(BUNDLED_DIR_NAME)
            .join("sdks")
            .join("python")
            .join("yi_connector.py")
            .is_file());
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

    #[test]
    fn ensure_bundled_extensions_materializes_all_feishu_modules_and_prunes_stale_files() {
        let tmp = tempfile::tempdir().unwrap();
        let connectors_dir = ensure_bundled_extensions(tmp.path()).expect("bundled dir materialized");
        let feishu_dir = connectors_dir.join("feishu-bot");
        for expected in [
            "manifest.json",
            "main.py",
            "frame.py",
            "scopes.py",
            "token_store.py",
            "client.py",
            "ws_client.py",
            "media.py",
            "auth.py",
            "streaming.py",
            "messaging.py",
            "tools_common.py",
            "tools_im.py",
            "tools_docs.py",
            "tools_drive_wiki.py",
            "tools_bitable.py",
            "tools_sheets.py",
            "tools_calendar.py",
            "tools_task.py",
        ] {
            assert!(
                feishu_dir.join(expected).is_file(),
                "bundled feishu-bot missing {expected}"
            );
        }

        // Plant a stale .py module and stale stamp, then re-materialize to verify pruning.
        let stale_py = feishu_dir.join("stale_legacy_module.py");
        fs::write(&stale_py, "# stale file\n").unwrap();
        fs::write(bundled_root(tmp.path()).join(STAMP_FILE), "outdated-stamp").unwrap();

        let connectors_dir2 = ensure_bundled_extensions(tmp.path()).expect("re-materialized");
        assert!(
            !connectors_dir2.join("feishu-bot").join("stale_legacy_module.py").exists(),
            "prune_stale_bundled_files must remove stale .py modules inside bundled connectors"
        );
        assert!(
            is_valid_bundled_tree(&bundled_root(tmp.path()), bundle_stamp()),
            "bundled tree must remain valid after pruning stale files"
        );
    }
}
