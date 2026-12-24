//! Generic Content-Length framed stdio JSON-RPC helper (LSP-style framing) for short-lived agent probes.

use crate::adapters;
use crate::probe::{ProbeEnv, Step};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use yi_proto::AppError;

const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_LINES: usize = 64;

/// Encode one JSON-RPC value as a `Content-Length` framed payload.
pub(crate) fn encode_lsp_frame(msg: &Value) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(msg)?;
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    Ok(out)
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut raw = Vec::new();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            if raw.is_empty() {
                return Ok(None);
            }
            return Ok(Some(String::from_utf8_lossy(&raw).into_owned()));
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if raw.len() + take > max_bytes {
                bail!("LSP header line exceeds maximum allowed length ({max_bytes} bytes)");
            }
            raw.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(Some(String::from_utf8_lossy(&raw).into_owned()));
        }
        let len = avail.len();
        if raw.len() + len > max_bytes {
            bail!("LSP header line exceeds maximum allowed length ({max_bytes} bytes)");
        }
        raw.extend_from_slice(avail);
        reader.consume(len);
    }
}

/// Read the next `Content-Length` framed JSON-RPC message from an async buffered reader.
/// Returns `Ok(None)` on clean EOF between frames.
pub(crate) async fn read_lsp_frame<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    let mut header_count = 0usize;
    let mut noise_lines = 0usize;
    loop {
        let Some(line) = read_bounded_line(reader, MAX_HEADER_LINE_BYTES).await? else {
            if saw_header {
                bail!("truncated LSP header before EOF");
            }
            return Ok(None);
        };
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        let parsed_header = trimmed
            .split_once(':')
            .filter(|(k, _)| is_valid_header_name(k.trim()));
        let is_known_lsp_header = parsed_header.is_some_and(|(k, _)| {
            let kt = k.trim();
            kt.eq_ignore_ascii_case("content-length") || kt.eq_ignore_ascii_case("content-type")
        });
        if let Some((k, v)) = parsed_header.filter(|_| saw_header || is_known_lsp_header) {
            saw_header = true;
            header_count += 1;
            if header_count > MAX_HEADER_LINES {
                bail!("LSP frame exceeded maximum header count ({MAX_HEADER_LINES})");
            }
            if k.trim().eq_ignore_ascii_case("content-length") {
                let len = v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| anyhow!("invalid Content-Length header value"))?;
                content_length = Some(len);
            }
        } else if !saw_header {
            // Ignore startup log lines (including colon-containing logs like `Warning: ...` or
            // `INFO: ready`) printed before the first genuine LSP header.
            noise_lines += 1;
            if noise_lines > MAX_HEADER_LINES {
                bail!("excessive non-header stdout before LSP frame");
            }
        } else {
            bail!("malformed LSP header line");
        }
    }
    let len = content_length.ok_or_else(|| anyhow!("missing Content-Length header"))?;
    if len > MAX_FRAME_BYTES {
        bail!("Content-Length frame exceeds maximum allowed size ({len} bytes)");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let v = serde_json::from_slice::<Value>(&buf)?;
    Ok(Some(v))
}

fn exited_unexpectedly(agent_id: &str) -> anyhow::Error {
    AppError::i18n(
        "quota.toolExitedUnexpectedly",
        format!("{agent_id} exited unexpectedly"),
    )
    .param("tool", agent_id)
    .param("agent", agent_id)
    .into()
}

async fn write_lsp_frames(
    stdin: &mut tokio::process::ChildStdin,
    msgs: &[Value],
    agent_id: &str,
) -> Result<()> {
    for m in msgs {
        let frame = encode_lsp_frame(m)?;
        if let Err(e) = stdin.write_all(&frame).await {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                return Err(exited_unexpectedly(agent_id));
            }
            return Err(e.into());
        }
    }
    if let Err(e) = stdin.flush().await {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            return Err(exited_unexpectedly(agent_id));
        }
        return Err(e.into());
    }
    Ok(())
}

/// Spawn a short-lived process speaking Content-Length framed JSON-RPC over stdio,
/// send `first`, and drive `on` until `Step::Done` or `timeout`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn converse_lsp_in_env(
    agent_id: &str,
    program: &Path,
    penv: &ProbeEnv,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    first: Vec<Value>,
    mut on: impl FnMut(&Value) -> Step,
) -> Result<()> {
    let args_owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let mut cmd: tokio::process::Command = adapters::std_command(program, &args_owned).into();
    crate::proctree::prepare(&mut cmd);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for k in &penv.env_unset {
        cmd.env_remove(k);
    }
    for (k, v) in &penv.env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    let mut child = crate::proctree::spawn(cmd)?;
    let tree = crate::proctree::Tree::attach(&child);
    let io_res = match (child.stdin.take(), child.stdout.take()) {
        (Some(mut stdin), Some(stdout)) => {
            let mut reader = BufReader::new(stdout);
            let r = tokio::time::timeout(timeout, async {
                write_lsp_frames(&mut stdin, &first, agent_id).await?;
                let mut drain_deadline: Option<tokio::time::Instant> = None;
                loop {
                    let frame = if let Some(deadline) = drain_deadline {
                        match tokio::time::timeout_at(deadline, read_lsp_frame(&mut reader)).await {
                            Ok(res) => res?,
                            Err(_) => return Ok(()),
                        }
                    } else {
                        read_lsp_frame(&mut reader).await?
                    };
                    let Some(v) = frame else {
                        return if drain_deadline.is_some() {
                            Ok(())
                        } else {
                            Err(exited_unexpectedly(agent_id))
                        };
                    };
                    match on(&v) {
                        Step::Send(ms) => {
                            drain_deadline = None;
                            write_lsp_frames(&mut stdin, &ms, agent_id).await?;
                        }
                        Step::Wait => {}
                        Step::Drain(dur) => {
                            drain_deadline
                                .get_or_insert_with(|| tokio::time::Instant::now() + dur);
                        }
                        Step::Done => return Ok(()),
                    }
                }
            })
            .await;
            drop(stdin);
            match r {
                Ok(res) => res,
                Err(_) => Err(AppError::timeout(
                    "quota.probeTimeout",
                    format!("Timed out querying {agent_id}"),
                )
                .param("tool", agent_id)
                .param("agent", agent_id)
                .into()),
            }
        }
        _ => Err(anyhow!("failed to open stdio pipes for {agent_id}")),
    };

    let _ = child.kill().await;
    tree.kill();
    let _ = child.wait().await;
    io_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn lsp_frame_roundtrip_multiple_messages() {
        let m1 = json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}});
        let m2 = json!({"jsonrpc": "2.0", "id": 2, "result": {"items": [1, 2, 3]}});
        let mut wire = encode_lsp_frame(&m1).unwrap();
        wire.extend_from_slice(&encode_lsp_frame(&m2).unwrap());

        let mut reader = BufReader::new(wire.as_slice());
        assert_eq!(read_lsp_frame(&mut reader).await.unwrap(), Some(m1));
        assert_eq!(read_lsp_frame(&mut reader).await.unwrap(), Some(m2));
        assert_eq!(read_lsp_frame(&mut reader).await.unwrap(), None);
    }

    #[tokio::test]
    async fn lsp_frame_handles_extra_headers_and_case_insensitivity() {
        let body = br#"{"id":7,"result":"ok"}"#;
        let wire = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        let mut full = wire;
        full.extend_from_slice(body);
        let mut reader = BufReader::new(full.as_slice());
        let parsed = read_lsp_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(parsed["id"], json!(7));
        assert_eq!(parsed["result"], json!("ok"));
    }

    #[tokio::test]
    async fn lsp_frame_skips_startup_noise_and_rejects_truncated_headers() {
        let body = br#"{"id":9,"result":"ready"}"#;
        let mut wire = format!(
            "Starting headless server...\n\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        wire.extend_from_slice(body);
        let mut reader = BufReader::new(wire.as_slice());
        let parsed = read_lsp_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(parsed["id"], json!(9));

        let truncated = b"Content-Length: 10\r\n";
        let mut r2 = BufReader::new(truncated.as_slice());
        assert!(read_lsp_frame(&mut r2).await.is_err());

        let bad_len = b"Content-Length: abc\r\n\r\n";
        let mut r3 = BufReader::new(bad_len.as_slice());
        assert!(read_lsp_frame(&mut r3).await.is_err());
    }
}
