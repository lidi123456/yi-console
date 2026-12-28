use super::{error_detail, ClientHub, LEGACY_MEDIA_CACHE_MAX_BYTES};
use crate::hosts::HostKind;
use anyhow::Result;
use serde_json::json;
use std::sync::Arc;
use yi_proto::{error_codes, AppError};

impl ClientHub {
    fn media_semaphore(&self, host: &str) -> Arc<tokio::sync::Semaphore> {
        let mut map = self.media_sems.lock().unwrap();
        map.entry(host.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(2)))
            .clone()
    }

    /// Legacy non-range wrapper over `serve_preview_range` (used by tests / simple callers).
    pub async fn serve_preview(&self, url_path: &str) -> Result<(Vec<u8>, &'static str)> {
        let resp = self.serve_preview_range(url_path, None, false).await?;
        let mime: &'static str = match resp.content_type.as_str() {
            "text/html; charset=utf-8" => "text/html; charset=utf-8",
            "text/css; charset=utf-8" => "text/css; charset=utf-8",
            "text/javascript; charset=utf-8" => "text/javascript; charset=utf-8",
            "application/json" => "application/json",
            "image/svg+xml" => "image/svg+xml",
            "image/png" => "image/png",
            "image/jpeg" => "image/jpeg",
            "image/gif" => "image/gif",
            "image/webp" => "image/webp",
            "image/x-icon" => "image/x-icon",
            "image/bmp" => "image/bmp",
            "image/avif" => "image/avif",
            "video/mp4" => "video/mp4",
            "video/webm" => "video/webm",
            "video/quicktime" => "video/quicktime",
            "video/ogg" => "video/ogg",
            "video/x-matroska" => "video/x-matroska",
            "video/x-msvideo" => "video/x-msvideo",
            "audio/mpeg" => "audio/mpeg",
            "audio/wav" => "audio/wav",
            "audio/ogg" => "audio/ogg",
            "audio/mp4" => "audio/mp4",
            "audio/flac" => "audio/flac",
            "audio/aac" => "audio/aac",
            "audio/webm" => "audio/webm",
            "application/pdf" => "application/pdf",
            "text/plain; charset=utf-8" => "text/plain; charset=utf-8",
            "application/xml" => "application/xml",
            _ => "application/octet-stream",
        };
        Ok((resp.body, mime))
    }

    /// Resolve a preview token path without reading file bytes (used by `preview_http`).
    pub(crate) fn resolve_preview_target(&self, url_path: &str) -> Result<crate::preview::ResolvedTarget> {
        self.previews.resolve(url_path)
    }

    /// Lazily start the loopback HTTP/1.1 Range server for streaming audio/video on custom-scheme platforms.
    pub(super) async fn ensure_media_http_base(self: &Arc<Self>) -> Result<String> {
        let srv = self
            .media_http
            .get_or_try_init(|| crate::preview_http::MediaHttpServer::start(Arc::downgrade(self)))
            .await?;
        Ok(srv.base_url.clone())
    }

    /// Preview files and sandboxed inline artifacts with full HTTP `HEAD` / `Range` (`206` / `416`)
    /// and unified CSP headers. Both Tauri `ahfs`, Android `ipc_bridge`, and `yi-web` `/fsv/` go through here.
    pub async fn serve_preview_range(
        &self,
        url_path: &str,
        range_header: Option<&str>,
        head_only: bool,
    ) -> Result<crate::preview::PreviewResponse> {
        use base64::Engine;
        use crate::preview::{
            browser_root_header_csp, inject_meta_csp, media_header_csp, notebook_shell_header_csp,
            parse_range_header, pdf_header_csp, resolve_byte_range, sandbox_header_csp,
            sandbox_meta_csp, PreviewFileKind, PreviewResponse, ResolvedTarget,
        };

        const LOCAL_RANGE_CHUNK: u64 = 4 * 1024 * 1024;
        const REMOTE_RANGE_CHUNK: u64 = 1024 * 1024;
        const MAX_FULL_SERVE: u64 = 50 * 1024 * 1024;

        let parsed_range = range_header.and_then(parse_range_header);
        let resolved = self.previews.resolve(url_path)?;

        match resolved {
            ResolvedTarget::NotebookShell {
                kind,
                allow_external,
            } => {
                let html = crate::preview::render_notebook_shell(kind, allow_external);
                let total = html.len() as u64;
                let csp = Some(notebook_shell_header_csp(kind, allow_external).to_string());
                Ok(PreviewResponse {
                    status: 200,
                    content_type: "text/html; charset=utf-8".into(),
                    content_length: total,
                    body: if head_only { Vec::new() } else { html },
                    accept_ranges: false,
                    content_range: None,
                    csp,
                })
            }

            ResolvedTarget::PdfShell => {
                let html = crate::pdf_shell::render_pdf_shell();
                let total = html.len() as u64;
                let csp = Some(crate::pdf_shell::pdf_shell_header_csp().to_string());
                Ok(PreviewResponse {
                    status: 200,
                    content_type: "text/html; charset=utf-8".into(),
                    content_length: total,
                    body: if head_only { Vec::new() } else { html },
                    accept_ranges: false,
                    content_range: None,
                    csp,
                })
            }

            ResolvedTarget::Inline {
                html,
                content_type,
                allow_external,
                ..
            } => {
                let total = html.len() as u64;
                let csp = Some(sandbox_header_csp(allow_external, false).to_string());
                if let Some(r) = parsed_range {
                    let Ok((start, end)) = resolve_byte_range(r, total, LOCAL_RANGE_CHUNK) else {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: content_type.into(),
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some(format!("bytes */{total}")),
                            csp,
                        });
                    };
                    let slice = if head_only {
                        Vec::new()
                    } else {
                        html[start as usize..=end as usize].to_vec()
                    };
                    return Ok(PreviewResponse {
                        status: 206,
                        content_type: content_type.into(),
                        content_length: end - start + 1,
                        body: slice,
                        accept_ranges: true,
                        content_range: Some(format!("bytes {start}-{end}/{total}")),
                        csp,
                    });
                }
                Ok(PreviewResponse {
                    status: 200,
                    content_type: content_type.into(),
                    content_length: total,
                    body: if head_only { Vec::new() } else { html },
                    accept_ranges: true,
                    content_range: None,
                    csp,
                })
            }

            ResolvedTarget::RootFile {
                host,
                root,
                path,
                chat_embed,
                ..
            } => {
                let ctype = crate::preview::mime(&path);
                let is_html = ctype.starts_with("text/html");
                let is_pdf = ctype.starts_with("application/pdf");
                let csp = Some(if chat_embed {
                    sandbox_header_csp(false, true).to_string()
                } else if is_pdf {
                    pdf_header_csp().to_string()
                } else {
                    browser_root_header_csp().to_string()
                });

                if self.host(&host).is_ok_and(|h| h.kind == HostKind::Local) {
                    // For chat-embedded HTML documents, inject `<meta>` CSP on full non-range responses.
                    let want_meta = chat_embed && is_html && parsed_range.is_none();
                    let path_c = path.clone();
                    let root_c = root.clone();
                    let slice = tokio::task::spawn_blocking(move || {
                        read_local_preview_slice(
                            &path_c,
                            Some(&root_c),
                            None,
                            if parsed_range.is_some() || head_only {
                                4 * 1024 * 1024 * 1024
                            } else {
                                MAX_FULL_SERVE
                            },
                            if want_meta { None } else { parsed_range },
                            head_only,
                            LOCAL_RANGE_CHUNK,
                        )
                    })
                    .await?
                    .map_err(|e| match e {
                        LocalPreviewErr::IdentityChanged => AppError::coded(
                            error_codes::NOT_FOUND,
                            "preview.expired",
                            "Preview URL has expired",
                        )
                        .into(),
                        LocalPreviewErr::Other(err) => err,
                    })?;
                    return Ok(build_local_slice_response(
                        slice,
                        ctype,
                        csp,
                        if want_meta { Some(sandbox_meta_csp(false, true)) } else { None },
                        head_only,
                    ));
                }

                // Remote RootFile
                if let Some(r) = parsed_range {
                    let _permit = self.media_semaphore(&host).acquire_owned().await?;
                    if let Ok(resp) = self
                        .serve_remote_raw_range(&host, &path, Some(&root), r, head_only, ctype, csp.clone())
                        .await
                    {
                        return Ok(resp);
                    }
                }
                let r = self
                    .rpc(&host, "fs.read", json!({ "path": path, "raw": true, "root": root }))
                    .await?;
                let b64 = r["base64"]
                    .as_str()
                    .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                let mut data = base64::engine::general_purpose::STANDARD.decode(b64)?;
                if chat_embed && is_html && parsed_range.is_none() {
                    if let Ok(s) = std::str::from_utf8(&data) {
                        data = inject_meta_csp(s, sandbox_meta_csp(false, true)).into_bytes();
                    }
                }
                let full_chunk = (data.len() as u64).max(1);
                Ok(slice_in_memory_response(&data, ctype, csp, parsed_range, head_only, full_chunk))
            }

            ResolvedTarget::SingleFile {
                host,
                path,
                token,
                identity,
                max_bytes,
                kind,
                allow_external,
                range_supported,
            } => {
                let ctype = match kind {
                    PreviewFileKind::Html => "text/html; charset=utf-8",
                    _ => crate::preview::mime(&path),
                };
                let csp = match kind {
                    PreviewFileKind::Html => Some(sandbox_header_csp(allow_external, false).to_string()),
                    PreviewFileKind::Pdf => Some(pdf_header_csp().to_string()),
                    PreviewFileKind::Video | PreviewFileKind::Audio => Some(media_header_csp().to_string()),
                    PreviewFileKind::Image => Some(
                        "sandbox; default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'"
                            .to_string(),
                    ),
                    PreviewFileKind::Generic => Some("sandbox; default-src 'none'".to_string()),
                };

                if self.host(&host).is_ok_and(|h| h.kind == HostKind::Local) {
                    if identity.is_none() {
                        self.previews.invalidate_file_token(&token);
                        return Err(AppError::coded(
                            error_codes::NOT_FOUND,
                            "preview.expired",
                            "Preview URL has expired",
                        )
                        .into());
                    }
                    let want_meta = matches!(kind, PreviewFileKind::Html);
                    let path_c = path.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        read_local_preview_slice(
                            &path_c,
                            None,
                            identity,
                            max_bytes,
                            if want_meta { None } else { parsed_range },
                            head_only,
                            LOCAL_RANGE_CHUNK,
                        )
                    })
                    .await?;
                    let slice = match res {
                        Ok(s) => s,
                        Err(LocalPreviewErr::IdentityChanged) => {
                            self.previews.invalidate_file_token(&token);
                            return Err(AppError::coded(
                                error_codes::NOT_FOUND,
                                "preview.expired",
                                "Preview URL has expired",
                            )
                            .into());
                        }
                        Err(LocalPreviewErr::Other(e)) => return Err(e),
                    };
                    if want_meta && !head_only && !yi_proto::media::sniff_html(&slice.data) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "fs.notHtml",
                            "File is not an HTML file",
                        )
                        .into());
                    }
                    return Ok(build_local_slice_response(
                        slice,
                        ctype,
                        csp,
                        if want_meta {
                            Some(sandbox_meta_csp(allow_external, false))
                        } else {
                            None
                        },
                        head_only,
                    ));
                }

                // Remote SingleFile
                if matches!(kind, PreviewFileKind::Html) {
                    let data = if range_supported {
                        let r = self
                            .rpc(&host, "fs.read", json!({ "path": path, "media": "html", "strict": true }))
                            .await?;
                        let b64 = r["base64"]
                            .as_str()
                            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                        base64::engine::general_purpose::STANDARD.decode(b64)?
                    } else {
                        let r = self.rpc(&host, "fs.read", json!({ "path": path, "raw": true })).await?;
                        let b64 = r["base64"]
                            .as_str()
                            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                        let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
                        if !yi_proto::media::sniff_html(&bytes) {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "fs.notHtml",
                                "File is not an HTML file",
                            )
                            .into());
                        }
                        bytes
                    };
                    let injected = match std::str::from_utf8(&data) {
                        Ok(s) => inject_meta_csp(s, sandbox_meta_csp(allow_external, false)).into_bytes(),
                        Err(_) => data,
                    };
                    let total = injected.len() as u64;
                    return Ok(PreviewResponse {
                        status: 200,
                        content_type: ctype.into(),
                        content_length: total,
                        body: if head_only { Vec::new() } else { injected },
                        accept_ranges: false,
                        content_range: None,
                        csp,
                    });
                }

                if kind.is_stream_media() {
                    if !range_supported {
                        if let Some((cached, eff_ctype)) = self.legacy_media_cache.lock().unwrap().get(&token) {
                            return Ok(slice_in_memory_response(
                                &cached,
                                &eff_ctype,
                                csp,
                                parsed_range,
                                head_only,
                                LOCAL_RANGE_CHUNK,
                            ));
                        }
                    }
                    let _permit = self.media_semaphore(&host).acquire_owned().await?;
                    let media_name = if matches!(kind, PreviewFileKind::Video) {
                        "video"
                    } else {
                        "audio"
                    };
                    if range_supported {
                        return self
                            .serve_remote_media_range(
                                &host,
                                &path,
                                media_name,
                                parsed_range,
                                head_only,
                                ctype,
                                csp,
                                REMOTE_RANGE_CHUNK,
                            )
                            .await;
                    }
                    // Re-check cache after acquiring semaphore in case a concurrent request just populated it
                    if let Some((cached, eff_ctype)) = self.legacy_media_cache.lock().unwrap().get(&token) {
                        return Ok(slice_in_memory_response(
                            &cached,
                            &eff_ctype,
                            csp,
                            parsed_range,
                            head_only,
                            LOCAL_RANGE_CHUNK,
                        ));
                    }
                    // Legacy remote daemon fallback: fetch raw once (<= 50 MiB), ALWAYS validate magic bytes locally,
                    // and buffer in `legacy_media_cache` so subsequent Range probes/seeks never re-download the file.
                    let r = self.rpc(&host, "fs.read", json!({ "path": path, "raw": true })).await?;
                    let b64 = r["base64"]
                        .as_str()
                        .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                    let data = base64::engine::general_purpose::STANDARD.decode(b64)?;
                    let sniff_kind = if matches!(kind, PreviewFileKind::Video) {
                        yi_proto::media::MediaKind::Video
                    } else {
                        yi_proto::media::MediaKind::Audio
                    };
                    let sniffed = yi_proto::media::sniff_media(sniff_kind, &data).ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            if matches!(kind, PreviewFileKind::Video) {
                                "fs.notVideo"
                            } else {
                                "fs.notAudio"
                            },
                            "File is not a supported media file",
                        )
                    })?;
                    let eff_ctype = if ctype == "application/octet-stream" { sniffed } else { ctype };
                    let data_arc = Arc::new(data);
                    let cached = data_arc.len() <= LEGACY_MEDIA_CACHE_MAX_BYTES;
                    if cached {
                        self.legacy_media_cache.lock().unwrap().insert(
                            token.clone(),
                            eff_ctype.to_string(),
                            data_arc.clone(),
                        );
                    }
                    let max_chunk = if cached {
                        LOCAL_RANGE_CHUNK
                    } else {
                        (data_arc.len() as u64).max(1)
                    };
                    return Ok(slice_in_memory_response(
                        &data_arc,
                        eff_ctype,
                        csp,
                        parsed_range,
                        head_only,
                        max_chunk,
                    ));
                }

                // Remote Image / Pdf / Generic
                let r = self.rpc(&host, "fs.read", json!({ "path": path, "raw": true })).await?;
                let b64 = r["base64"]
                    .as_str()
                    .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                let data = base64::engine::general_purpose::STANDARD.decode(b64)?;
                let full_chunk = (data.len() as u64).max(1);
                Ok(slice_in_memory_response(&data, ctype, csp, parsed_range, head_only, full_chunk))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_remote_media_range(
        &self,
        host: &str,
        path: &str,
        media_name: &str,
        parsed_range: Option<crate::preview::ByteRange>,
        head_only: bool,
        fallback_ctype: &'static str,
        csp: Option<String>,
        max_chunk: u64,
    ) -> Result<crate::preview::PreviewResponse> {
        use base64::Engine;
        use crate::preview::{resolve_byte_range, ByteRange, PreviewResponse};

        if head_only || matches!(parsed_range, Some(ByteRange::Suffix(_))) {
            let probe = self
                .rpc(
                    host,
                    "fs.read",
                    json!({ "path": path, "media": media_name, "strict": true, "probe": true }),
                )
                .await?;
            let total = probe["size"].as_u64().unwrap_or(0);
            let ctype = probe["mimeType"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_ctype)
                .to_string();
            if let Some(r) = parsed_range {
                let Ok((start, end)) = resolve_byte_range(r, total, max_chunk) else {
                    return Ok(PreviewResponse {
                        status: 416,
                        content_type: ctype,
                        body: Vec::new(),
                        content_length: 0,
                        accept_ranges: true,
                        content_range: Some(format!("bytes */{total}")),
                        csp,
                    });
                };
                if head_only {
                    return Ok(PreviewResponse {
                        status: 206,
                        content_type: ctype,
                        body: Vec::new(),
                        content_length: end - start + 1,
                        accept_ranges: true,
                        content_range: Some(format!("bytes {start}-{end}/{total}")),
                        csp,
                    });
                }
                let want = end - start + 1;
                let chunk_r = self
                    .rpc(
                        host,
                        "fs.read",
                        json!({ "path": path, "media": media_name, "strict": true, "offset": start, "length": want }),
                    )
                    .await?;
                let b64 = chunk_r["base64"]
                    .as_str()
                    .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
                let got_end = start + (body.len() as u64).saturating_sub(1);
                return Ok(PreviewResponse {
                    status: 206,
                    content_type: ctype,
                    content_length: body.len() as u64,
                    body,
                    accept_ranges: true,
                    content_range: Some(format!("bytes {start}-{got_end}/{total}")),
                    csp,
                });
            }
            return Ok(PreviewResponse {
                status: 200,
                content_type: ctype,
                body: Vec::new(),
                content_length: total,
                accept_ranges: true,
                content_range: None,
                csp,
            });
        }

        // Single-RTT path for Bounded / FromStart Range requests
        if let Some(r) = parsed_range {
            let (start, want) = match r {
                ByteRange::Bounded { start, end } => {
                    if start > end {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: fallback_ctype.into(),
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some("bytes */*".into()),
                            csp,
                        });
                    }
                    (start, (end - start + 1).min(max_chunk))
                }
                ByteRange::FromStart(start) => (start, max_chunk),
                ByteRange::Suffix(_) => unreachable!(),
            };
            let res = self
                .rpc(
                    host,
                    "fs.read",
                    json!({ "path": path, "media": media_name, "strict": true, "offset": start, "length": want }),
                )
                .await;
            match res {
                Ok(chunk_r) => {
                    let total = chunk_r["size"].as_u64().unwrap_or(0);
                    let ctype = chunk_r["mimeType"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(fallback_ctype)
                        .to_string();
                    if total == 0 || start >= total {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: ctype,
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some(format!("bytes */{total}")),
                            csp,
                        });
                    }
                    let b64 = chunk_r["base64"]
                        .as_str()
                        .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                    let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
                    if body.is_empty() {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: ctype,
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some(format!("bytes */{total}")),
                            csp,
                        });
                    }
                    let end = start + body.len() as u64 - 1;
                    return Ok(PreviewResponse {
                        status: 206,
                        content_type: ctype,
                        content_length: body.len() as u64,
                        body,
                        accept_ranges: true,
                        content_range: Some(format!("bytes {start}-{end}/{total}")),
                        csp,
                    });
                }
                Err(e) if error_detail(&e).is_some_and(|d| d.key == "fs.invalidRange") => {
                    let total = self
                        .rpc(
                            host,
                            "fs.read",
                            json!({ "path": path, "media": media_name, "strict": true, "probe": true }),
                        )
                        .await
                        .ok()
                        .and_then(|p| p["size"].as_u64())
                        .unwrap_or(0);
                    return Ok(PreviewResponse {
                        status: 416,
                        content_type: fallback_ctype.into(),
                        body: Vec::new(),
                        content_length: 0,
                        accept_ranges: true,
                        content_range: Some(format!("bytes */{total}")),
                        csp,
                    });
                }
                Err(e) => return Err(e),
            }
        }

        // Non-range full GET (<= 50 MiB, e.g. Blob fallback)
        let r = self
            .rpc(host, "fs.read", json!({ "path": path, "media": media_name, "strict": true }))
            .await?;
        let ctype = r["mimeType"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_ctype)
            .to_string();
        let b64 = r["base64"]
            .as_str()
            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
        let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
        Ok(PreviewResponse {
            status: 200,
            content_type: ctype,
            content_length: body.len() as u64,
            body,
            accept_ranges: true,
            content_range: None,
            csp,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_remote_raw_range(
        &self,
        host: &str,
        path: &str,
        root: Option<&str>,
        range: crate::preview::ByteRange,
        head_only: bool,
        ctype: &'static str,
        csp: Option<String>,
    ) -> Result<crate::preview::PreviewResponse> {
        use base64::Engine;
        use crate::preview::{ByteRange, PreviewResponse};

        let max_chunk: u64 = 1024 * 1024;
        let (start, want) = match range {
            ByteRange::Bounded { start, end } if start <= end => (start, (end - start + 1).min(max_chunk)),
            ByteRange::FromStart(start) => (start, max_chunk),
            _ => return Err(anyhow::anyhow!("unsupported suffix on remote raw range")),
        };
        let r = self
            .rpc(
                host,
                "fs.read",
                json!({ "path": path, "raw": true, "root": root, "offset": start, "length": want }),
            )
            .await?;
        if r["rangeSupported"].as_bool() != Some(true) {
            return Err(anyhow::anyhow!("legacy daemon without range support"));
        }
        let total = r["size"].as_u64().unwrap_or(0);
        if total == 0 || start >= total {
            return Ok(PreviewResponse {
                status: 416,
                content_type: ctype.into(),
                body: Vec::new(),
                content_length: 0,
                accept_ranges: true,
                content_range: Some(format!("bytes */{total}")),
                csp,
            });
        }
        let b64 = r["base64"]
            .as_str()
            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
        let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
        let len = body.len() as u64;
        if len == 0 {
            return Ok(PreviewResponse {
                status: 416,
                content_type: ctype.into(),
                body: Vec::new(),
                content_length: 0,
                accept_ranges: true,
                content_range: Some(format!("bytes */{total}")),
                csp,
            });
        }
        let end = start + len - 1;
        Ok(PreviewResponse {
            status: 206,
            content_type: ctype.into(),
            content_length: len,
            body: if head_only { Vec::new() } else { body },
            accept_ranges: true,
            content_range: Some(format!("bytes {start}-{end}/{total}")),
            csp,
        })
    }
}

#[derive(Debug)]
pub(super) enum LocalPreviewErr {
    IdentityChanged,
    Other(anyhow::Error),
}

pub(super) fn open_local_preview_file(p: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(p)
    }
    #[cfg(not(unix))]
    {
        std::fs::File::open(p)
    }
}

pub(super) fn local_file_identity(file: &std::fs::File, meta: &std::fs::Metadata) -> Result<crate::preview::FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        Ok(crate::preview::FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let _ = meta;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(AppError::i18n(
                "preview.fileIdentityFailed",
                format!("Failed to read local file identity: {err}"),
            )
            .param("cause", err.to_string())
            .into());
        }
        Ok(crate::preview::FileIdentity {
            dev: info.dwVolumeSerialNumber as u64,
            ino: ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        Err(AppError::unsupported(
            "preview.fileIdentityUnsupported",
            "Local preview file identity verification is not supported on this platform",
        )
        .into())
    }
}

struct LocalPreviewSlice {
    total: u64,
    range: Option<(u64, u64)>,
    unsatisfiable: bool,
    data: Vec<u8>,
}

fn build_local_slice_response(
    slice: LocalPreviewSlice,
    ctype: &'static str,
    csp: Option<String>,
    inject_meta: Option<&'static str>,
    head_only: bool,
) -> crate::preview::PreviewResponse {
    if slice.unsatisfiable {
        return crate::preview::PreviewResponse {
            status: 416,
            content_type: ctype.into(),
            body: Vec::new(),
            content_length: 0,
            accept_ranges: true,
            content_range: Some(format!("bytes */{}", slice.total)),
            csp,
        };
    }
    if let Some((start, end)) = slice.range {
        let len = end - start + 1;
        return crate::preview::PreviewResponse {
            status: 206,
            content_type: ctype.into(),
            content_length: len,
            body: if head_only { Vec::new() } else { slice.data },
            accept_ranges: true,
            content_range: Some(format!("bytes {start}-{end}/{}", slice.total)),
            csp,
        };
    }
    let mut data = slice.data;
    if let Some(meta_csp) = inject_meta {
        if !head_only {
            if let Ok(s) = std::str::from_utf8(&data) {
                data = crate::preview::inject_meta_csp(s, meta_csp).into_bytes();
            }
        }
    }
    let content_length = if head_only { slice.total } else { data.len() as u64 };
    crate::preview::PreviewResponse {
        status: 200,
        content_type: ctype.into(),
        content_length,
        body: if head_only { Vec::new() } else { data },
        accept_ranges: inject_meta.is_none(),
        content_range: None,
        csp,
    }
}

fn slice_in_memory_response(
    data: &[u8],
    ctype: &str,
    csp: Option<String>,
    parsed_range: Option<crate::preview::ByteRange>,
    head_only: bool,
    max_chunk: u64,
) -> crate::preview::PreviewResponse {
    let total = data.len() as u64;
    if let Some(r) = parsed_range {
        let Ok((start, end)) = crate::preview::resolve_byte_range(r, total, max_chunk) else {
            return crate::preview::PreviewResponse {
                status: 416,
                content_type: ctype.into(),
                body: Vec::new(),
                content_length: 0,
                accept_ranges: true,
                content_range: Some(format!("bytes */{total}")),
                csp,
            };
        };
        let len = end - start + 1;
        let body = if head_only {
            Vec::new()
        } else {
            data[start as usize..=end as usize].to_vec()
        };
        return crate::preview::PreviewResponse {
            status: 206,
            content_type: ctype.into(),
            content_length: len,
            body,
            accept_ranges: true,
            content_range: Some(format!("bytes {start}-{end}/{total}")),
            csp,
        };
    }
    crate::preview::PreviewResponse {
        status: 200,
        content_type: ctype.into(),
        content_length: total,
        body: if head_only { Vec::new() } else { data.to_vec() },
        accept_ranges: true,
        content_range: None,
        csp,
    }
}

fn read_local_preview_slice(
    path: &str,
    root: Option<&str>,
    expected_id: Option<crate::preview::FileIdentity>,
    max_bytes: u64,
    range: Option<crate::preview::ByteRange>,
    head_only: bool,
    max_chunk: u64,
) -> std::result::Result<LocalPreviewSlice, LocalPreviewErr> {
    use std::io::{Read, Seek, SeekFrom};
    let mut p = crate::localipc::expand_path(path);
    if let Some(root) = root {
        let root = std::fs::canonicalize(crate::localipc::expand_path(root)).map_err(|e| LocalPreviewErr::Other(e.into()))?;
        let real = std::fs::canonicalize(&p).map_err(|e| LocalPreviewErr::Other(e.into()))?;
        if !real.starts_with(&root) {
            return Err(LocalPreviewErr::Other(
                AppError::forbidden(
                    "preview.outsideRoot",
                    "Cannot read files outside the preview directory",
                )
                .into(),
            ));
        }
        p = real;
    }
    let mut file = open_local_preview_file(&p).map_err(|e| {
        if expected_id.is_some() && e.kind() == std::io::ErrorKind::NotFound {
            LocalPreviewErr::IdentityChanged
        } else {
            LocalPreviewErr::Other(e.into())
        }
    })?;
    let meta = file.metadata().map_err(|e| LocalPreviewErr::Other(e.into()))?;
    if !meta.is_file() {
        return Err(if expected_id.is_some() {
            LocalPreviewErr::IdentityChanged
        } else {
            LocalPreviewErr::Other(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "preview.notAFile",
                    "Not a valid file",
                )
                .into(),
            )
        });
    }
    if let Some(expected) = expected_id {
        let actual = local_file_identity(&file, &meta).map_err(LocalPreviewErr::Other)?;
        if actual != expected {
            return Err(LocalPreviewErr::IdentityChanged);
        }
    }
    let total = meta.len();
    if total > max_bytes {
        return Err(LocalPreviewErr::Other(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.fileTooLarge",
                "File is too large and exceeds the limit",
            )
            .into(),
        ));
    }
    if let Some(r) = range {
        let Ok((start, end)) = crate::preview::resolve_byte_range(r, total, max_chunk) else {
            return Ok(LocalPreviewSlice {
                total,
                range: None,
                unsatisfiable: true,
                data: Vec::new(),
            });
        };
        if head_only {
            return Ok(LocalPreviewSlice {
                total,
                range: Some((start, end)),
                unsatisfiable: false,
                data: Vec::new(),
            });
        }
        let want = end - start + 1;
        file.seek(SeekFrom::Start(start))
            .map_err(|e| LocalPreviewErr::Other(e.into()))?;
        let mut buf = Vec::with_capacity(want as usize);
        file.take(want)
            .read_to_end(&mut buf)
            .map_err(|e| LocalPreviewErr::Other(e.into()))?;
        let actual_end = if buf.is_empty() {
            return Ok(LocalPreviewSlice {
                total,
                range: None,
                unsatisfiable: true,
                data: Vec::new(),
            });
        } else {
            start + buf.len() as u64 - 1
        };
        return Ok(LocalPreviewSlice {
            total,
            range: Some((start, actual_end)),
            unsatisfiable: false,
            data: buf,
        });
    }
    if head_only {
        return Ok(LocalPreviewSlice {
            total,
            range: None,
            unsatisfiable: false,
            data: Vec::new(),
        });
    }
    let full_cap = max_bytes.min(50 * 1024 * 1024);
    if total > full_cap {
        return Err(LocalPreviewErr::Other(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.fileTooLarge",
                "File is too large and exceeds the limit",
            )
            .into(),
        ));
    }
    let mut buf = Vec::with_capacity(total as usize);
    file.take(full_cap.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| LocalPreviewErr::Other(e.into()))?;
    if buf.len() as u64 > full_cap {
        return Err(LocalPreviewErr::Other(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.fileTooLarge",
                "File is too large and exceeds the limit",
            )
            .into(),
        ));
    }
    Ok(LocalPreviewSlice {
        total,
        range: None,
        unsatisfiable: false,
        data: buf,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn read_local_preview(
    path: &str,
    root: Option<&str>,
    expected_id: Option<crate::preview::FileIdentity>,
    max_bytes: u64,
) -> std::result::Result<Vec<u8>, LocalPreviewErr> {
    read_local_preview_slice(path, root, expected_id, max_bytes, None, false, 4 * 1024 * 1024).map(|s| s.data)
}
