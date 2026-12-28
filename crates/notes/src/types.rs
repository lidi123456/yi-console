use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VaultConfig {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub is_default: bool,
    pub daily_folder: String,
    pub daily_format: String,
    pub attachment_folder: String,
    pub created_at: i64,
    /// True if a `.obsidian` directory was detected inside `root_path`
    #[serde(default)]
    pub is_obsidian: bool,
    /// True if the vault root directory currently exists and is readable
    #[serde(default = "yes")]
    pub available: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotesSettings {
    #[serde(default = "yes")]
    pub mcp_enabled: bool,
    /// "direct" | "confirm" | "readonly"
    #[serde(default = "default_write_policy")]
    pub write_policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_vault_id: Option<String>,
    /// Guide structured AI sessions to save long-form user deliverables as platform Notes artifacts
    #[serde(default = "yes")]
    pub artifact_enabled: bool,
    /// Optional target vault ID for AI artifacts (falls back to active_vault_id when None)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_vault_id: Option<String>,
    /// Root folder inside the target vault for AI artifacts (default "AI Artifacts")
    #[serde(default = "default_artifact_folder")]
    pub artifact_folder: String,
    /// Subfolder grouping for AI artifacts: "project" | "date" | "flat"
    #[serde(default = "default_artifact_group_by")]
    pub artifact_group_by: String,
    /// Write behavior for isolated AI artifacts: "direct" (default) | "followPolicy"
    /// Note: write_policy == "readonly" and readOnlyReview always take strict precedence.
    #[serde(default = "default_artifact_write_mode")]
    pub artifact_write_mode: String,
    /// Allow AI sessions in `plan` permission mode to create/iterate current-session artifacts
    #[serde(default = "yes")]
    pub allow_artifacts_in_plan: bool,
}

fn default_write_policy() -> String {
    "direct".into()
}

fn default_artifact_folder() -> String {
    "AI Artifacts".into()
}

fn default_artifact_group_by() -> String {
    "project".into()
}

fn default_artifact_write_mode() -> String {
    "direct".into()
}

fn default_doc_kind() -> String {
    "markdown".into()
}

impl Default for NotesSettings {
    fn default() -> Self {
        Self {
            mcp_enabled: true,
            write_policy: default_write_policy(),
            active_vault_id: None,
            artifact_enabled: true,
            artifact_vault_id: None,
            artifact_folder: default_artifact_folder(),
            artifact_group_by: default_artifact_group_by(),
            artifact_write_mode: default_artifact_write_mode(),
            allow_artifacts_in_plan: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteSessionLink {
    pub id: String,
    pub vault_id: String,
    pub rel_path: String,
    pub host_id: String,
    pub session_id: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub title_snapshot: String,
    #[serde(default)]
    pub tool_snapshot: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineHeading {
    pub level: u8,
    pub text: String,
    /// 1-based line number in the full file (including frontmatter)
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteBlock {
    pub id: String,
    /// 1-based start line in the full file (including frontmatter)
    pub start_line: usize,
    /// 1-based end line in the full file (inclusive)
    pub end_line: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnchorCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    /// 1-based line number in the full file
    pub line: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockSearchHit {
    pub path: String,
    pub title: String,
    pub folder: String,
    pub block_id: String,
    pub line: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalLinkRef {
    /// "web" | "code" | "file"
    pub kind: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default)]
    pub in_frontmatter: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingUnlinkedHit {
    pub target_path: String,
    pub target_title: String,
    pub matched_term: String,
    /// 1-based line number in the source file
    pub line: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlinkRef {
    pub raw: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default)]
    pub is_embed: bool,
    #[serde(default)]
    pub in_frontmatter: bool,
    /// Resolved vault-relative path when target exists in this vault
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    /// 1-based line number in the full file
    pub line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BacklinkHit {
    pub source_path: String,
    pub source_title: String,
    pub line: usize,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default)]
    pub is_embed: bool,
    #[serde(default)]
    pub in_frontmatter: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_term: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteMeta {
    pub vault_id: String,
    pub path: String,
    pub folder: String,
    pub title: String,
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub checks_done: usize,
    pub checks_total: usize,
    pub created_at: i64,
    pub updated_at: i64,
    pub size_bytes: u64,
    pub etag: String,
    #[serde(default)]
    pub sessions: Vec<NoteSessionLink>,
    #[serde(default)]
    pub in_trash: bool,
    /// "markdown" | "notebook"
    #[serde(default = "default_doc_kind")]
    pub doc_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteDetail {
    pub meta: NoteMeta,
    pub raw: String,
    pub body: String,
    pub properties: Map<String, Value>,
    pub outline: Vec<OutlineHeading>,
    #[serde(default)]
    pub blocks: Vec<NoteBlock>,
    pub outlinks: Vec<OutlinkRef>,
    pub backlinks: Vec<BacklinkHit>,
    #[serde(default)]
    pub unlinked_mentions: Vec<BacklinkHit>,
    #[serde(default)]
    pub external_links: Vec<ExternalLinkRef>,
    pub frontmatter_lines: usize,
}

fn default_graph_node_kind() -> String {
    "note".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub path: String,
    pub title: String,
    pub folder: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub link_count: usize,
    #[serde(default)]
    pub is_focus: bool,
    /// "note" | "unresolved" | "attachment" | "session"
    #[serde(default = "default_graph_node_kind")]
    pub kind: String,
    /// Preferred creation timestamp in ms (YAML `created` first, falling back to file `created_at`)
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultGraph {
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: Vec<GraphEdge>,
    /// Compact `[sourceIdx, targetIdx]` edge list indexing into `nodes` (populated when `compact: true`)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edge_pairs: Vec<[usize; 2]>,
    #[serde(default)]
    pub total_notes: usize,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderNode {
    pub path: String,
    pub name: String,
    pub note_count: usize,
    #[serde(default)]
    pub children: Vec<FolderNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagCount {
    pub tag: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectCount {
    pub project: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingWrite {
    pub pending_id: String,
    pub vault_id: String,
    pub op: String,
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_asset_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_asset_sha256: Option<String>,
    pub summary: String,
    pub host_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_kind: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchLineMatch {
    /// 1-based physical line number (for .md / .html) or 1-based page number (for .pdf)
    pub line: usize,
    pub text: String,
    /// Highlight spans as `[startUtf16, endUtf16]` code-unit indices into `text`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub meta: NoteMeta,
    pub score: i64,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<SearchLineMatch>,
    #[serde(default)]
    pub match_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub undo_id: String,
    pub vault_id: String,
    pub kind: String,
    pub rel_path: String,
    pub from_path: Option<String>,
    pub before_raw: Option<String>,
    pub after_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_asset_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_asset_base64: Option<String>,
    pub actor: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteBookmark {
    pub id: String,
    pub vault_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// "file" | "heading" | "block" | "search" | "folder" | "group"
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Optional heading (`#Heading`) or block (`#^block-id`) subpath
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub sort_order: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbedResolveResult {
    /// "note" | "image" | "pdf" | "audio" | "video" | "missing" | "cycle"
    pub kind: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}
