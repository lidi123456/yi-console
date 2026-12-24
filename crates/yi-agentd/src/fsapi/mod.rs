//! File browsing: list directories, read files, plus writing, creating, renaming and deleting from the session's file panel.

mod grep_replace;
mod notebook;
mod search_index;
mod tree_read;
mod write_upload;
#[cfg(test)]
mod tests;

pub use grep_replace::{grep, replace, GrepOpts, ReplaceFile};
pub(crate) use grep_replace::glob_set;
pub use notebook::{read_notebook, read_notebook_output, write_notebook};
pub use search_index::search;
pub(crate) use search_index::file_list;
#[cfg(test)]
pub(crate) use search_index::invalidate_file_list_cache;
pub use tree_read::{
    list, read, read_if_changed, read_image_if_changed, read_media, read_raw_if_changed,
    read_raw_range, roots,
};
#[cfg(test)]
pub(crate) use tree_read::{read_image, read_raw};
pub use write_upload::{delete, mkdir, open_native, rename, upload, write};

use std::path::Path;
use yi_proto::{error_codes, AppError};

/// Limit for things that need the raw file content, like downloads and PDF previews: 50MB (about 67MB in JSON after base64)
pub(crate) const MAX_RAW: u64 = 50 * 1024 * 1024;

fn map_not_found(path: &Path, e: std::io::Error) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        AppError::coded(
            error_codes::NOT_FOUND,
            "fs.notFound",
            format!("Path not found: {}", path.display()),
        )
        .param("path", path.display().to_string())
        .into()
    } else {
        e.into()
    }
}

fn dir_not_found(dir: &Path) -> anyhow::Error {
    AppError::coded(
        error_codes::NOT_FOUND,
        "fs.dirNotFound",
        format!("Directory not found: {}", dir.display()),
    )
    .param("path", dir.display().to_string())
    .into()
}

fn is_directory_err() -> anyhow::Error {
    AppError::coded(
        error_codes::INVALID_PARAMS,
        "fs.isDirectory",
        "Path is a directory",
    )
    .into()
}

fn mtime(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Windows canonicalize adds a `\\?\` prefix; strip it for display
pub(crate) fn strip_verbatim(s: &str) -> String {
    match s.strip_prefix(r"\\?\") {
        // Only strip the prefix from drive-letter paths; \\?\UNC\server\share becomes \\server\share again
        Some(r) if r.as_bytes().get(1) == Some(&b':') => r.to_string(),
        Some(r) if r.starts_with(r"UNC\") => format!(r"\\{}", &r[4..]),
        _ => s.to_string(),
    }
}
