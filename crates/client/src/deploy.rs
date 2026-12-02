//! Remote deployment of yi-agentd: detect platform → upload the matching binary over SFTP → optionally register an autostart service.

use crate::ssh::SshSession;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use yi_proto::AppError;

const DETECT_TIMEOUT: Duration = Duration::from_secs(20);
const SFTP_OP_TIMEOUT: Duration = Duration::from_secs(30);
// OpenSSH sftp-server advertises max_write_len = 261,120 (256 KiB - 1024); 128 KiB avoids splitting every chunk and keeps 8 concurrent writes within 1 MiB.
const SFTP_WRITE_CHUNK_SIZE: usize = 128 * 1024;
const UNIX_ATOMIC_REPLACE_CMD: &str = r#"mv -f "$HOME/.yi-console/bin/yi-agentd.new" "$HOME/.yi-console/bin/yi-agentd""#;
const WIN_ROLLBACK_CMD: &str = r#"if exist "%USERPROFILE%\.yi-console\bin\yi-agentd.exe" (echo YI_TARGET_OK) else (if exist "%USERPROFILE%\.yi-console\bin\yi-agentd.exe.old" move /Y "%USERPROFILE%\.yi-console\bin\yi-agentd.exe.old" "%USERPROFILE%\.yi-console\bin\yi-agentd.exe" >nul && echo YI_RESTORED)"#;

pub struct StagedUpload {
    sftp: Option<russh_sftp::client::SftpSession>,
    platform: Platform,
    tmp_path: String,
    target_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinRollback {
    TargetOk,
    Restored,
    Failed,
}

fn classify_win_rollback(stdout: &str) -> WinRollback {
    if stdout.contains("YI_TARGET_OK") {
        WinRollback::TargetOk
    } else if stdout.contains("YI_RESTORED") {
        WinRollback::Restored
    } else {
        WinRollback::Failed
    }
}

async fn sftp_timeout<T, E: std::fmt::Display>(
    timeout_key: &'static str,
    timeout_msg: &'static str,
    fail_key: &'static str,
    fail_prefix: &'static str,
    fut: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    tokio::time::timeout(SFTP_OP_TIMEOUT, fut)
        .await
        .map_err(|_| AppError::timeout(timeout_key, timeout_msg))?
        .map_err(|e| {
            AppError::i18n(fail_key, format!("{fail_prefix}: {e}"))
                .param("cause", e.to_string())
                .into()
        })
}

#[derive(Debug, Clone)]
pub struct Platform {
    /// linux / macos / windows
    pub os: String,
    /// x86_64 / aarch64
    pub arch: String,
    pub yi_agentd_present: bool,
}

impl Platform {
    pub fn is_windows(&self) -> bool {
        self.os == "windows"
    }

    /// Path of the remote yi-agentd (relative to home; SFTP starts in the home directory)
    pub fn rel_path(&self) -> &'static str {
        if self.is_windows() {
            ".yi-console/bin/yi-agentd.exe"
        } else {
            ".yi-console/bin/yi-agentd"
        }
    }

    pub fn command(&self, args: &str) -> String {
        if self.is_windows() {
            format!(r#""%USERPROFILE%\.yi-console\bin\yi-agentd.exe" {args}"#)
        } else {
            format!(r#"exec "$HOME/.yi-console/bin/yi-agentd" {args}"#)
        }
    }
}

fn norm_arch(a: &str) -> String {
    match a.trim().to_lowercase().as_str() {
        "x86_64" | "amd64" | "x64" => "x86_64".into(),
        "aarch64" | "arm64" => "aarch64".into(),
        other => other.to_string(),
    }
}

pub async fn detect(s: &SshSession) -> Result<Platform> {
    let out = s
        .exec_timeout(
            r#"uname -sm; test -x "$HOME/.yi-console/bin/yi-agentd" && echo YI_AGENTD_OK"#,
            DETECT_TIMEOUT,
        )
        .await?;
    let first = out.stdout.lines().next().unwrap_or("").trim().to_string();
    let mut parts = first.split_whitespace();
    let (sys, mach) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if sys == "Linux" || sys == "Darwin" {
        return Ok(Platform {
            os: if sys == "Linux" { "linux" } else { "macos" }.into(),
            arch: norm_arch(mach),
            yi_agentd_present: out.stdout.contains("YI_AGENTD_OK"),
        });
    }
    // The default shell of Windows OpenSSH is cmd
    let out = s
        .exec_timeout(
            r#"echo WIN %PROCESSOR_ARCHITECTURE% & if exist "%USERPROFILE%\.yi-console\bin\yi-agentd.exe" echo YI_AGENTD_OK"#,
            DETECT_TIMEOUT,
        )
        .await?;
    if out.stdout.contains("WIN ") {
        let arch = out
            .stdout
            .split_whitespace()
            .nth(1)
            .map(norm_arch)
            .unwrap_or_else(|| "x86_64".into());
        return Ok(Platform {
            os: "windows".into(),
            arch,
            yi_agentd_present: out.stdout.contains("YI_AGENTD_OK"),
        });
    }
    Err(AppError::unsupported(
        "deploy.unknownRemoteOs",
        format!("Unable to recognize remote OS (uname output: {first})"),
    )
    .param("output", first)
    .into())
}

/// yi-agentd binaries shipped with the client: <dir>/yi-agentd-<os>-<arch>[.exe]
pub fn local_binary(dir: Option<&Path>, os: &str, arch: &str) -> Option<PathBuf> {
    let name = format!(
        "yi-agentd-{os}-{arch}{}",
        if os == "windows" { ".exe" } else { "" }
    );
    let mut cands = vec![];
    if let Some(d) = dir {
        cands.push(d.join(&name));
    }
    if let Ok(d) = std::env::var("YI_CONSOLE_AGENTD_DIR") {
        cands.push(PathBuf::from(d).join(&name));
    }
    cands.into_iter().find(|p| p.is_file())
}

/// Upload the new yi-agentd to a `.new` temp path without touching the active binary yet.
pub async fn stage_upload(
    s: &SshSession,
    p: &Platform,
    local: &Path,
    progress: impl Fn(u64, u64),
) -> Result<StagedUpload> {
    let data = tokio::fs::read(local).await?;
    let sftp = s.sftp().await?;
    for d in [".yi-console", ".yi-console/bin"] {
        let exists = tokio::time::timeout(SFTP_OP_TIMEOUT, sftp.try_exists(d))
            .await
            .map_err(|_| {
                AppError::timeout(
                    "deploy.checkDirTimeout",
                    format!("Timed out checking remote directory {d}"),
                )
                .param("dir", d)
            })?
            .unwrap_or(false);
        if !exists {
            sftp_timeout(
                "deploy.createRemoteDirTimeout",
                "Timed out creating remote directory",
                "deploy.createRemoteDirFailed",
                "Failed to create remote directory",
                sftp.create_dir(d),
            )
            .await?;
        }
    }
    let target = p.rel_path().to_string();
    let tmp = format!("{target}.new");
    {
        let mut f = sftp_timeout(
            "deploy.uploadCreateTimeout",
            "Timed out starting upload",
            "deploy.uploadCreateFailed",
            "Failed to start upload",
            sftp.create(&tmp),
        )
        .await?;
        let total = data.len() as u64;
        let mut sent = 0u64;
        for chunk in data.chunks(SFTP_WRITE_CHUNK_SIZE) {
            sftp_timeout(
                "deploy.uploadWriteTimeout",
                "Timed out uploading data",
                "deploy.uploadWriteFailed",
                "Failed to upload data",
                f.write_all(chunk),
            )
            .await?;
            sent += chunk.len() as u64;
            progress(sent, total);
        }
        sftp_timeout(
            "deploy.uploadFlushTimeout",
            "Timed out flushing uploaded file",
            "deploy.uploadFlushFailed",
            "Failed to flush uploaded file",
            f.flush(),
        )
        .await?;
        sftp_timeout(
            "deploy.uploadCloseTimeout",
            "Timed out closing uploaded file",
            "deploy.uploadCloseFailed",
            "Failed to close uploaded file",
            f.shutdown(),
        )
        .await?;
    }
    if !p.is_windows() {
        let mut attrs = russh_sftp::protocol::FileAttributes::empty();
        attrs.permissions = Some(0o755);
        sftp_timeout(
            "deploy.chmodTimeout",
            "Timed out setting file permissions",
            "deploy.chmodFailed",
            "Failed to set file permissions",
            sftp.set_metadata(&tmp, attrs),
        )
        .await?;
        let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
    }
    Ok(StagedUpload {
        sftp: if p.is_windows() { Some(sftp) } else { None },
        platform: p.clone(),
        tmp_path: tmp,
        target_path: target,
    })
}

/// Atomically swap the staged `.new` binary into place (or on Windows, move `.old` aside and roll back if the second rename fails).
pub async fn commit_upload(s: &SshSession, mut staged: StagedUpload) -> Result<()> {
    if !staged.platform.is_windows() {
        let out = s.exec_timeout(UNIX_ATOMIC_REPLACE_CMD, DETECT_TIMEOUT).await?;
        if out.code != Some(0) {
            let detail = format!("{}{}", out.stdout, out.stderr);
            return Err(AppError::i18n(
                "deploy.replaceTargetFailed",
                format!("Failed to replace target binary: {detail}"),
            )
            .param("cause", detail)
            .into());
        }
        return Ok(());
    }
    let sftp = match staged.sftp.take() {
        Some(sftp) => sftp,
        None => s.sftp().await?,
    };
    let target = &staged.target_path;
    let tmp = &staged.tmp_path;
    let old = format!("{target}.old");
    let target_exists = tokio::time::timeout(SFTP_OP_TIMEOUT, sftp.try_exists(target))
        .await
        .map_err(|_| AppError::timeout("deploy.checkTargetTimeout", "Timed out checking target binary"))?
        .unwrap_or(false);
    let mut moved_old = false;
    if target_exists {
        // Windows can't overwrite a running exe, but can rename it
        let _ = tokio::time::timeout(SFTP_OP_TIMEOUT, sftp.remove_file(&old)).await;
        sftp_timeout(
            "deploy.backupOldTimeout",
            "Timed out backing up previous binary",
            "deploy.backupOldFailed",
            "Failed to back up previous binary",
            sftp.rename(target, &old),
        )
        .await?;
        moved_old = true;
    }
    if let Err(err) = sftp_timeout(
        "deploy.replaceTargetTimeout",
        "Timed out replacing target binary",
        "deploy.replaceTargetFailed",
        "Failed to replace target binary",
        sftp.rename(tmp, target),
    )
    .await
    {
        if moved_old {
            if let Ok(Ok(true)) = tokio::time::timeout(Duration::from_secs(10), sftp.try_exists(target)).await {
                let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
                return Ok(());
            }
            let sftp_restored = matches!(
                tokio::time::timeout(Duration::from_secs(15), sftp.rename(&old, target)).await,
                Ok(Ok(()))
            );
            let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
            if sftp_restored {
                return Err(err);
            }
            if let Ok(out) = s.exec_timeout(WIN_ROLLBACK_CMD, DETECT_TIMEOUT).await {
                match classify_win_rollback(&out.stdout) {
                    WinRollback::TargetOk => return Ok(()),
                    WinRollback::Restored => return Err(err),
                    WinRollback::Failed => {}
                }
            }
            let err_detail = crate::error_detail(&err);
            let err_msg = format!("{err:#}");
            return Err(AppError::i18n(
                "deploy.rollbackFailed",
                format!("{err_msg}; failed to restore previous yi-agentd.exe, please check the remote directory"),
            )
            .param_cause("cause", err_detail, err_msg)
            .into());
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
        return Err(err);
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
    Ok(())
}

/// Upload (or upgrade) yi-agentd. Writes a temp file and swaps it into place.
pub async fn upload(s: &SshSession, p: &Platform, local: &Path, progress: impl Fn(u64, u64)) -> Result<()> {
    let staged = stage_upload(s, p, local, progress).await?;
    commit_upload(s, staged).await
}

pub async fn install_service(s: &SshSession, p: &Platform) -> Result<String> {
    let out = s.exec(&p.command("install")).await?;
    if out.code != Some(0) {
        let detail = format!("{}{}", out.stdout, out.stderr);
        return Err(AppError::i18n(
            "deploy.installServiceFailed",
            format!("Failed to register startup service: {detail}"),
        )
        .param("cause", detail)
        .into());
    }
    Ok(out.stdout.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        classify_win_rollback, WinRollback, SFTP_WRITE_CHUNK_SIZE, UNIX_ATOMIC_REPLACE_CMD,
        WIN_ROLLBACK_CMD,
    };

    #[test]
    fn sftp_write_chunk_fits_openssh_max_write_len() {
        assert!(SFTP_WRITE_CHUNK_SIZE > 0 && SFTP_WRITE_CHUNK_SIZE <= 261_120);
    }

    #[test]
    fn atomic_replace_and_rollback_commands() {
        assert!(UNIX_ATOMIC_REPLACE_CMD.contains("mv -f"));
        assert!(UNIX_ATOMIC_REPLACE_CMD.contains("yi-agentd.new"));
        assert!(UNIX_ATOMIC_REPLACE_CMD.contains("yi-agentd\""));
        assert!(WIN_ROLLBACK_CMD.contains("YI_TARGET_OK"));
        assert!(WIN_ROLLBACK_CMD.contains("YI_RESTORED"));
        assert!(WIN_ROLLBACK_CMD.contains("yi-agentd.exe.old"));

        assert_eq!(classify_win_rollback("YI_TARGET_OK\r\n"), WinRollback::TargetOk);
        assert_eq!(classify_win_rollback("YI_RESTORED\r\n"), WinRollback::Restored);
        assert_eq!(classify_win_rollback(""), WinRollback::Failed);
    }
}
