//! Remote deployment of yi-agentd: detect platform → upload the matching binary over SFTP → optionally register an autostart service.

use crate::ssh::SshSession;
use anyhow::Result;
use base64::Engine;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use yi_proto::AppError;

const DETECT_TIMEOUT: Duration = Duration::from_secs(20);
const DECOMPRESS_TIMEOUT: Duration = Duration::from_secs(60);
const SFTP_OP_TIMEOUT: Duration = Duration::from_secs(30);
// OpenSSH sftp-server advertises max_write_len = 261,120 (256 KiB - 1024); 128 KiB avoids splitting every chunk and keeps 8 concurrent writes within 1 MiB.
const SFTP_WRITE_CHUNK_SIZE: usize = 128 * 1024;
const ON_THE_FLY_GZIP_MIN_BYTES: usize = 256 * 1024;
const UNIX_DETECT_CMD: &str = r#"uname -sm; sh -c 'test -x "$HOME/.yi-console/bin/yi-agentd" && echo YI_AGENTD_OK; (command -v gzip >/dev/null 2>&1 || command -v gunzip >/dev/null 2>&1) && echo YI_GZIP_OK'"#;
const WIN_DETECT_CMD: &str = r#"echo WIN %PROCESSOR_ARCHITECTURE% & (if exist "%USERPROFILE%\.yi-console\bin\yi-agentd.exe" echo YI_AGENTD_OK) & (where powershell >nul 2>nul && echo YI_GZIP_OK)"#;
const UNIX_DECOMPRESS_CMD: &str = r#"sh -c 'if command -v gzip >/dev/null 2>&1; then gzip -dc "$HOME/.yi-console/bin/yi-agentd.new.gz" >| "$HOME/.yi-console/bin/yi-agentd.new"; else gunzip -c "$HOME/.yi-console/bin/yi-agentd.new.gz" >| "$HOME/.yi-console/bin/yi-agentd.new"; fi && chmod 755 "$HOME/.yi-console/bin/yi-agentd.new" && rm -f "$HOME/.yi-console/bin/yi-agentd.new.gz"'"#;
const WIN_DECOMPRESS_PS: &str = "$ErrorActionPreference='Stop';$b=Join-Path $env:USERPROFILE '.yi-console\\bin';$s=Join-Path $b 'yi-agentd.exe.new.gz';$d=Join-Path $b 'yi-agentd.exe.new';$i=[IO.File]::OpenRead($s);try{$g=New-Object IO.Compression.GZipStream($i,[IO.Compression.CompressionMode]::Decompress);try{$o=[IO.File]::Create($d);try{$g.CopyTo($o)}finally{$o.Dispose()}}finally{$g.Dispose()}}finally{$i.Dispose()};Remove-Item -Force $s";
const UNIX_ATOMIC_REPLACE_CMD: &str = r#"mv -f "$HOME/.yi-console/bin/yi-agentd.new" "$HOME/.yi-console/bin/yi-agentd""#;
const WIN_ROLLBACK_CMD: &str = r#"if exist "%USERPROFILE%\.yi-console\bin\yi-agentd.exe" (echo YI_TARGET_OK) else (if exist "%USERPROFILE%\.yi-console\bin\yi-agentd.exe.old" move /Y "%USERPROFILE%\.yi-console\bin\yi-agentd.exe.old" "%USERPROFILE%\.yi-console\bin\yi-agentd.exe" >nul && echo YI_RESTORED)"#;

fn win_decompress_cmd() -> String {
    let utf16: Vec<u8> = WIN_DECOMPRESS_PS
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    format!("powershell -NoProfile -NonInteractive -EncodedCommand {encoded}")
}

fn has_marker(stdout: &str, marker: &str) -> bool {
    stdout.lines().any(|line| line.trim() == marker)
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn gunzip_bytes(gz: &[u8]) -> Result<Vec<u8>> {
    let mut dec = GzDecoder::new(gz);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}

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
    /// Whether the remote host can decompress `.gz` uploads (`gzip`/`gunzip` on Unix, PowerShell on Windows).
    pub remote_gzip: bool,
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

fn parse_unix_detect(stdout: &str) -> Option<Platform> {
    let first = stdout.lines().next().unwrap_or("").trim();
    let mut parts = first.split_whitespace();
    let (sys, mach) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if sys == "Linux" || sys == "Darwin" {
        return Some(Platform {
            os: if sys == "Linux" { "linux" } else { "macos" }.into(),
            arch: norm_arch(mach),
            yi_agentd_present: has_marker(stdout, "YI_AGENTD_OK"),
            remote_gzip: has_marker(stdout, "YI_GZIP_OK"),
        });
    }
    None
}

fn parse_win_detect(stdout: &str) -> Option<Platform> {
    let arch = stdout.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("WIN ")?;
        let mut parts = rest.split_whitespace();
        let token = parts.next()?;
        if parts.next().is_some() || token.is_empty() || token.contains('%') {
            return None;
        }
        Some(norm_arch(token))
    })?;
    Some(Platform {
        os: "windows".into(),
        arch,
        yi_agentd_present: has_marker(stdout, "YI_AGENTD_OK"),
        remote_gzip: has_marker(stdout, "YI_GZIP_OK"),
    })
}

pub async fn detect(s: &SshSession) -> Result<Platform> {
    detect_with_hint(s, None).await
}

/// Detect the remote OS/arch and yi-agentd presence. When `os_hint` is `"windows"` (from persisted
/// `HostConfig.remote_os`), tries the Windows cmd probe first to avoid wasting an SSH exec RTT on `uname`.
pub async fn detect_with_hint(s: &SshSession, os_hint: Option<&str>) -> Result<Platform> {
    if os_hint == Some("windows") {
        let win_out = s.exec_timeout(WIN_DETECT_CMD, DETECT_TIMEOUT).await?;
        if let Some(p) = parse_win_detect(&win_out.stdout) {
            return Ok(p);
        }
        let unix_out = s.exec_timeout(UNIX_DETECT_CMD, DETECT_TIMEOUT).await?;
        if let Some(p) = parse_unix_detect(&unix_out.stdout) {
            return Ok(p);
        }
        let first = unix_out.stdout.lines().next().unwrap_or("").trim().to_string();
        return Err(AppError::unsupported(
            "deploy.unknownRemoteOs",
            format!("Unable to recognize remote OS (uname output: {first})"),
        )
        .param("output", first)
        .into());
    }

    let out = s.exec_timeout(UNIX_DETECT_CMD, DETECT_TIMEOUT).await?;
    if let Some(p) = parse_unix_detect(&out.stdout) {
        return Ok(p);
    }
    let first = out.stdout.lines().next().unwrap_or("").trim().to_string();
    // The default shell of Windows OpenSSH is cmd
    let out = s.exec_timeout(WIN_DETECT_CMD, DETECT_TIMEOUT).await?;
    if let Some(p) = parse_win_detect(&out.stdout) {
        return Ok(p);
    }
    Err(AppError::unsupported(
        "deploy.unknownRemoteOs",
        format!("Unable to recognize remote OS (uname output: {first})"),
    )
    .param("output", first)
    .into())
}

/// Pick `<dir>/<name>` or `<dir>/<name>.gz` when present.
///
/// If both exist in the same directory (for example after an in-place upgrade that switched
/// packaging format without removing stale files), prefer whichever has the newer modification
/// time so an older leftover binary never shadows a newly installed one. Ties prefer the
/// uncompressed binary to avoid redundant local decompression.
pub(crate) fn pick_newest_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let raw = dir.join(name);
    let gz = dir.join(format!("{name}.gz"));
    match (raw.is_file(), gz.is_file()) {
        (true, false) => Some(raw),
        (false, true) => Some(gz),
        (false, false) => None,
        (true, true) => {
            let raw_mtime = std::fs::metadata(&raw).and_then(|m| m.modified()).ok();
            let gz_mtime = std::fs::metadata(&gz).and_then(|m| m.modified()).ok();
            match (raw_mtime, gz_mtime) {
                (Some(r), Some(g)) if g > r => Some(gz),
                (None, Some(_)) => Some(gz),
                _ => Some(raw),
            }
        }
    }
}

/// yi-agentd binaries shipped with the client:
/// `<dir>/yi-agentd-<os>-<arch>[.exe]` (or `<dir>/yi-agentd-<os>-<arch>[.exe].gz`).
pub fn local_binary(dir: Option<&Path>, os: &str, arch: &str) -> Option<PathBuf> {
    let name = format!(
        "yi-agentd-{os}-{arch}{}",
        if os == "windows" { ".exe" } else { "" }
    );
    if let Some(d) = dir {
        if let Some(p) = pick_newest_in_dir(d, &name) {
            return Some(p);
        }
    }
    if let Ok(d) = std::env::var("YI_CONSOLE_AGENTD_DIR") {
        if let Some(p) = pick_newest_in_dir(&PathBuf::from(d), &name) {
            return Some(p);
        }
    }
    None
}

enum UploadPayload {
    /// Upload gzip bytes and decompress remotely; `raw` holds the original bytes if we compressed on the fly.
    Gzip { gz: Vec<u8>, raw: Option<Vec<u8>> },
    /// Upload raw uncompressed binary bytes directly over SFTP.
    Raw(Vec<u8>),
}

async fn upload_sftp_file(
    sftp: &russh_sftp::client::SftpSession,
    remote_path: &str,
    data: &[u8],
    progress: &(impl Fn(u64, u64) + ?Sized),
) -> Result<()> {
    let mut f = sftp_timeout(
        "deploy.uploadCreateTimeout",
        "Timed out starting upload",
        "deploy.uploadCreateFailed",
        "Failed to start upload",
        sftp.create(remote_path),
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
    Ok(())
}

async fn ensure_remote_dirs(sftp: &russh_sftp::client::SftpSession) -> Result<()> {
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
    Ok(())
}

async fn finish_raw_staged_upload(
    sftp: russh_sftp::client::SftpSession,
    p: &Platform,
    tmp: String,
    target: String,
    raw_bytes: &[u8],
    progress: &(impl Fn(u64, u64) + ?Sized),
) -> Result<StagedUpload> {
    upload_sftp_file(&sftp, &tmp, raw_bytes, progress).await?;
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

/// Upload the new yi-agentd to a `.new` temp path without touching the active binary yet.
///
/// When the remote host supports gzip decompression, transfers a `.gz` archive and decompresses
/// it remotely into `.new`. If gzip is absent on the remote host (or remote decompression fails),
/// transparently decompresses locally and uploads the raw binary directly over SFTP.
pub async fn stage_upload(
    s: &SshSession,
    p: &Platform,
    local: &Path,
    progress: impl Fn(u64, u64),
) -> Result<StagedUpload> {
    let file_bytes = tokio::fs::read(local).await?;
    let input_is_gz = crate::localbin::is_gzip_path(local);
    let payload = if p.remote_gzip && input_is_gz {
        UploadPayload::Gzip {
            gz: file_bytes,
            raw: None,
        }
    } else if p.remote_gzip && file_bytes.len() >= ON_THE_FLY_GZIP_MIN_BYTES {
        let raw = file_bytes;
        let (raw, gz) = tokio::task::spawn_blocking(move || {
            let gz = gzip_bytes(&raw).ok();
            (raw, gz)
        })
        .await?;
        match gz {
            Some(gz) if gz.len() < raw.len() => UploadPayload::Gzip { gz, raw: Some(raw) },
            _ => UploadPayload::Raw(raw),
        }
    } else if input_is_gz {
        let raw = tokio::task::spawn_blocking(move || gunzip_bytes(&file_bytes)).await??;
        UploadPayload::Raw(raw)
    } else {
        UploadPayload::Raw(file_bytes)
    };

    let target = p.rel_path().to_string();
    let tmp = format!("{target}.new");

    match payload {
        UploadPayload::Gzip { gz, raw } => {
            let gz_tmp = format!("{tmp}.gz");
            let sftp = s.sftp().await?;
            ensure_remote_dirs(&sftp).await?;
            upload_sftp_file(&sftp, &gz_tmp, &gz, &progress).await?;
            // Close the SFTP channel before running remote decompression so peak concurrent
            // SSH channels stay at 1 (required on sshd servers configured with MaxSessions 1).
            let _ = tokio::time::timeout(Duration::from_secs(5), sftp.close()).await;
            drop(sftp);

            let cmd = if p.is_windows() {
                win_decompress_cmd()
            } else {
                UNIX_DECOMPRESS_CMD.to_string()
            };
            let decomp_ok = match s.exec_timeout(&cmd, DECOMPRESS_TIMEOUT).await {
                Ok(out) if out.code == Some(0) => true,
                Ok(out) => {
                    eprintln!(
                        "remote gzip decompression exited with {:?} ({}{}), falling back to raw SFTP upload",
                        out.code, out.stdout, out.stderr
                    );
                    false
                }
                Err(e) => {
                    eprintln!(
                        "remote gzip decompression failed ({e:#}), falling back to raw SFTP upload"
                    );
                    false
                }
            };
            if decomp_ok {
                return Ok(StagedUpload {
                    sftp: None,
                    platform: p.clone(),
                    tmp_path: tmp,
                    target_path: target,
                });
            }

            let raw_bytes = match raw {
                Some(r) => r,
                None => tokio::task::spawn_blocking(move || gunzip_bytes(&gz)).await??,
            };
            let sftp = s.sftp().await?;
            let _ = tokio::time::timeout(Duration::from_secs(5), sftp.remove_file(&gz_tmp)).await;
            let _ = tokio::time::timeout(Duration::from_secs(5), sftp.remove_file(&tmp)).await;
            finish_raw_staged_upload(sftp, p, tmp, target, &raw_bytes, &progress).await
        }
        UploadPayload::Raw(raw_bytes) => {
            let sftp = s.sftp().await?;
            ensure_remote_dirs(&sftp).await?;
            finish_raw_staged_upload(sftp, p, tmp, target, &raw_bytes, &progress).await
        }
    }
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
        classify_win_rollback, gunzip_bytes, gzip_bytes, has_marker, local_binary,
        parse_win_detect, win_decompress_cmd, WinRollback, SFTP_WRITE_CHUNK_SIZE,
        UNIX_ATOMIC_REPLACE_CMD, UNIX_DECOMPRESS_CMD, UNIX_DETECT_CMD, WIN_DECOMPRESS_PS,
        WIN_DETECT_CMD, WIN_ROLLBACK_CMD,
    };
    use base64::Engine;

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

    #[test]
    fn detect_and_decompress_commands_and_gzip_roundtrip() {
        // POSIX syntax must stay inside `sh -c '...'` so non-POSIX login shells (fish/csh/tcsh) work.
        assert!(UNIX_DETECT_CMD.starts_with("uname -sm; sh -c '"));
        assert!(UNIX_DETECT_CMD.ends_with('\''));
        assert!(UNIX_DETECT_CMD.contains("YI_GZIP_OK"));
        assert!(WIN_DETECT_CMD.contains("YI_GZIP_OK"));
        assert!(UNIX_DECOMPRESS_CMD.starts_with("sh -c '"));
        assert!(UNIX_DECOMPRESS_CMD.ends_with('\''));
        assert!(UNIX_DECOMPRESS_CMD.contains("gzip -dc"));
        assert!(UNIX_DECOMPRESS_CMD.contains("gunzip -c"));
        assert!(UNIX_DECOMPRESS_CMD.contains(">|"));
        assert!(UNIX_DECOMPRESS_CMD.contains("chmod 755"));
        assert!(UNIX_DECOMPRESS_CMD.contains("rm -f"));

        let ps_cmd = win_decompress_cmd();
        let encoded = ps_cmd
            .strip_prefix("powershell -NoProfile -NonInteractive -EncodedCommand ")
            .expect("powershell encoded command prefix");
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let u16s: Vec<u16> = decoded_bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&u16s).unwrap(), WIN_DECOMPRESS_PS);

        assert!(has_marker("Linux x86_64\nYI_AGENTD_OK\nYI_GZIP_OK\n", "YI_GZIP_OK"));
        assert!(has_marker("WIN AMD64 \r\nYI_GZIP_OK\r\n", "YI_GZIP_OK"));
        assert!(!has_marker("Linux x86_64\nYI_AGENTD_OK\n", "YI_GZIP_OK"));

        let sample = b"hello yi-agentd binary payload".repeat(256);
        let gz = gzip_bytes(&sample).unwrap();
        assert!(gz.len() < sample.len());
        assert_eq!(gunzip_bytes(&gz).unwrap(), sample);
        assert!(gunzip_bytes(b"corrupt").is_err());
    }

    #[test]
    fn local_binary_picks_newer_when_raw_and_gzip_coexist() {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir().unwrap();
        let gz_path = tmp.path().join("yi-agentd-linux-x86_64.gz");
        std::fs::write(&gz_path, b"gz").unwrap();
        assert_eq!(
            local_binary(Some(tmp.path()), "linux", "x86_64"),
            Some(gz_path.clone())
        );

        let now = SystemTime::now();
        let older = now - Duration::from_secs(120);
        let newer = now - Duration::from_secs(10);

        // Stale uncompressed binary + newer .gz (e.g. upgrading from raw installer to .gz installer)
        let raw_path = tmp.path().join("yi-agentd-linux-x86_64");
        std::fs::write(&raw_path, b"raw-old").unwrap();
        std::fs::File::options().write(true).open(&raw_path).unwrap().set_modified(older).unwrap();
        std::fs::File::options().write(true).open(&gz_path).unwrap().set_modified(newer).unwrap();
        assert_eq!(
            local_binary(Some(tmp.path()), "linux", "x86_64"),
            Some(gz_path.clone())
        );

        // Newer uncompressed binary + stale .gz (e.g. upgrading from .gz build back to raw installer)
        std::fs::File::options().write(true).open(&gz_path).unwrap().set_modified(older).unwrap();
        std::fs::File::options().write(true).open(&raw_path).unwrap().set_modified(newer).unwrap();
        assert_eq!(
            local_binary(Some(tmp.path()), "linux", "x86_64"),
            Some(raw_path.clone())
        );

        // Exact mtime tie prefers uncompressed binary
        std::fs::File::options().write(true).open(&gz_path).unwrap().set_modified(newer).unwrap();
        assert_eq!(
            local_binary(Some(tmp.path()), "linux", "x86_64"),
            Some(raw_path)
        );

        let win_gz = tmp.path().join("yi-agentd-windows-x86_64.exe.gz");
        std::fs::write(&win_gz, b"win-gz").unwrap();
        assert_eq!(
            local_binary(Some(tmp.path()), "windows", "x86_64"),
            Some(win_gz)
        );
    }

    #[test]
    fn parse_win_detect_is_line_anchored_and_rejects_unexpanded_vars() {
        // Real Windows cmd output (including trailing space before `&` and optional MOTD banner).
        let p = parse_win_detect("Welcome banner\r\nWIN AMD64 \r\nYI_AGENTD_OK\r\nYI_GZIP_OK\r\n")
            .expect("valid windows output");
        assert_eq!(p.os, "windows");
        assert_eq!(p.arch, "x86_64");
        assert!(p.yi_agentd_present);
        assert!(p.remote_gzip);

        let arm = parse_win_detect("WIN ARM64\r\n").expect("valid windows arm64");
        assert_eq!(arm.arch, "aarch64");
        assert!(!arm.yi_agentd_present);

        // Unix shell running `WIN_DETECT_CMD` echoes literal `%PROCESSOR_ARCHITECTURE%` -> must return None to fall back.
        assert!(parse_win_detect("WIN %PROCESSOR_ARCHITECTURE%\n").is_none());
        // Substring `"WIN "` inside a MOTD sentence or multi-word line must not match.
        assert!(parse_win_detect("Welcome to WIN server\n").is_none());
        assert!(parse_win_detect("WIN some banner text\n").is_none());
        assert!(parse_win_detect("WIN \n").is_none());
    }
}
