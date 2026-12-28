//! Jupyter `.ipynb` notebook indexing, large-output detachment (`__yiOutputRef`),
//! lossless original-disk rehydration, history output stripping, structured nbformat 4.5 building,
//! Markdown export, and slim AI MCP inspection.

mod export_mcp;
mod parse_serialize;
mod patch_ops;
mod rehydrate_budget;

pub use export_mcp::{
    collect_text_for_secret_check, export_notebook_to_markdown, extract_cell_image,
    summarize_notebook_for_mcp,
};
pub use parse_serialize::{
    extract_notebook_search_cells, index_notebook_from_raw, index_notebook_from_raw_with_times,
    is_notebook_path, is_valid_cell_id, normalize_source_text, strip_notebook_ext,
    to_nbformat_source_lines, validate_notebook_json, DetachedOutput,
};
pub use patch_ops::{
    apply_notebook_cell_ops, apply_notebook_properties, build_notebook_json,
    summarize_notebook_diff, sync_notebook_title,
};
pub use rehydrate_budget::{
    detach_disk_matching_outputs, detach_large_outputs, extract_detached_output,
    rehydrate_outputs_from_disk, restore_history_snapshot, strip_outputs_for_history,
};

pub const MAX_NOTEBOOK_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_NOTEBOOK_INDEX_BYTES: usize = 64 * 1024;
pub const INLINE_OUTPUT_THRESHOLD: usize = 128 * 1024;
pub const MAX_SINGLE_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
pub const HISTORY_STRIP_OUTPUT_BYTES: usize = 32 * 1024;
pub const MAX_NOTEBOOK_HISTORY_PER_FILE: usize = 20;

const OUTPUT_REF_KEY: &str = "__yiOutputRef";
const HISTORY_STRIPPED_KEY: &str = "__yiHistoryStripped";
