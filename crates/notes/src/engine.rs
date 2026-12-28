//! Core Notes engine: coordinates Vault disk operations, in-memory indexes, sidecar SQLite,
//! external filesystem change polling, and `ClientHub` event broadcasts.

use crate::board;
use crate::canvas;
use crate::embed;
use crate::html;
use crate::markdown::{
    append_block_id_to_line, apply_properties, extract_anchor_candidates, make_etag, parse_blocks,
    parse_doc, parse_outline, rewrite_all_links, rewrite_all_links_for_move, split_frontmatter,
    toggle_check_at_line, validate_property_keys,
};
use crate::mcp;
use crate::notebook;
use crate::query;
use crate::search_db::SearchDb;
use crate::store::{canonical_display, now_ms, sniff_obsidian_prefs, Store};
use crate::types::{
    HistoryEntry, NoteBookmark, NoteDetail, NoteMeta, NoteSessionLink, PendingWrite, VaultConfig,
};
use crate::vault::{
    atomic_write, ensure_markdown_path, ensure_note_path, index_note_from_raw, is_note_file_name,
    max_bytes_for_note_path, normalize_folder, normalize_rel_path, overwrite_image_asset,
    probe_dir_mtimes,
    read_asset_chunk, read_image_asset, resolve_existing_image_asset,
    resolve_existing_media_asset, resolve_in_vault, sanitize_filename, save_media_asset,
    strip_note_ext, GraphDirection, GraphOptions, VaultIndex, VaultPollOutcome,
    VaultWatchCoordinator, DEFAULT_WATCH_PROBE_INTERVAL_MS, MAX_ASSET_BYTES,
    MAX_ASSET_CHUNK_BYTES, MAX_NOTE_BYTES, MAX_SVG_ASSET_BYTES,
};
use anyhow::{bail, Result};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use yi_client::ext::Identity;
use yi_client::ClientHub;
use yi_proto::{error_codes, AppError};

fn doc_kind_for_path(path: &str) -> &'static str {
    if notebook::is_notebook_path(path) {
        "notebook"
    } else if html::is_html_path(path) {
        "html"
    } else if canvas::is_canvas_path(path) {
        "canvas"
    } else {
        "markdown"
    }
}

fn ext_for_path(path: &str) -> &'static str {
    if notebook::is_notebook_path(path) {
        "ipynb"
    } else if html::is_html_path(path) {
        "html"
    } else if canvas::is_canvas_path(path) {
        "canvas"
    } else {
        "md"
    }
}

/// Extract the canonical session agent/tool identifier from a v2 or v1 `SessionInfo` JSON object.
fn extract_session_agent(s: &Value) -> String {
    if let Some(a) = s["agent"].as_str().map(str::trim).filter(|v| !v.is_empty()) {
        return a.to_string();
    }
    let tool = s["tool"].as_str().map(str::trim).unwrap_or("");
    if tool == "acp" {
        if let Some(aid) = s["acpAgentId"].as_str().map(str::trim).filter(|v| !v.is_empty()) {
            return format!("acp:{aid}");
        }
    }
    tool.to_string()
}

const WELCOME_NOTE: &str = "\
---
tags:
  - guide
pinned: true
---
A universal local Markdown workspace — compatible with **Obsidian** vaults and tightly integrated with your AI coding sessions.

## Quick Tips

- **Rich WYSIWYG Editing**: Click anywhere to edit headings, bold text, checkboxes, tables, `[[wikilinks]]`, Mermaid diagrams, and Excalidraw whiteboards directly; press `Ctrl/Cmd+E` anytime to inspect raw Markdown and YAML.
- **Slash Commands**: Type `/` to insert headings, task lists, tables, math formulas, flowcharts, or an interactive whiteboard.
- **Opt-in Task Tracking**: Add a `status` property (`todo`, `in_progress`, `in_review`, `done`) to include a note in the Kanban board.
- **Mount Obsidian Vault**: Open the vault switcher in the top-left to mount any existing local Markdown or Obsidian folder.
- **AI Loop**: Open **AI Side Chat** (`Ctrl/Cmd+J`), type `@` in any chat composer to cite a note, or press `Ctrl/Cmd+Shift+N` anywhere for Quick Capture.

## Checklist

- [ ] Try checking off this item directly in the document
- [ ] Press `Ctrl/Cmd+O` to jump to or create another note
";

#[derive(Debug, Clone, Default)]
pub(crate) struct ObservedSession {
    pub title: String,
    pub tool: String,
    pub permission_mode: String,
    pub read_only_review: bool,
}

fn is_read_only_session_json(s: &Value) -> bool {
    s["review"].is_object() || s["collab"]["readOnly"].as_bool() == Some(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionModeState {
    Normal,
    Plan,
    ReadOnlyReview,
    UnknownLiveHost,
}

const BOARD_LOCK_TTL: Duration = Duration::from_secs(60);
const BOARD_BRIDGE_TTL: Duration = Duration::from_secs(90);

fn validate_board_png_size(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.invalidBase64",
            "Whiteboard PNG image is empty",
        ));
    }
    if bytes.len() > MAX_ASSET_BYTES {
        bail!(AppError::coded(
            error_codes::INVALID_PARAMS,
            "notes.assetTooLarge",
            "Whiteboard PNG exceeds 15 MiB size limit",
        ));
    }
    Ok(())
}

pub struct Engine {
    pub(crate) hub: Arc<ClientHub>,
    pub(crate) store: Store,
    pub(crate) search_db: SearchDb,
    search_sync_mu: Mutex<()>,
    pub(crate) identity: Identity,
    pub(crate) indexes: RwLock<HashMap<String, Arc<VaultIndex>>>,
    pub(crate) watcher: Arc<VaultWatchCoordinator>,
    sessions: Mutex<HashMap<(String, String), ObservedSession>>,
    session_policies: Mutex<HashMap<(String, String), String>>,
    connected_hosts: Mutex<HashSet<String>>,
    vault_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    board_renders: Mutex<HashMap<String, oneshot::Sender<Result<String, String>>>>,
    board_locks: Mutex<HashMap<(String, String), HashMap<String, Instant>>>,
    board_bridge_clients: Mutex<HashMap<String, Instant>>,
    /// Tracks `(vault_id, canonical_asset_rel_lower, host_id, session_id)` whiteboards created by AI sessions.
    session_created_boards: Mutex<HashSet<(String, String, String, String)>>,
}

impl Engine {
    pub fn new(hub: &Arc<ClientHub>, store: Store, identity: Identity, default_vault_dir: &Path) -> Result<Arc<Self>> {
        let def = store.ensure_default_vault(default_vault_dir)?;
        // Seed a helpful welcome note only if the default vault is brand-new and completely empty
        let def_root = Path::new(&def.root_path);
        if is_dir_empty(def_root) {
            let _ = atomic_write(&def_root.join("Welcome.md"), WELCOME_NOTE.as_bytes());
        }

        let search_db_path = store.db_path().with_file_name("notes-search.db");
        let search_db = SearchDb::open(&search_db_path)?;

        let engine = Arc::new(Self {
            hub: hub.clone(),
            store,
            search_db,
            search_sync_mu: Mutex::new(()),
            identity,
            indexes: RwLock::new(HashMap::new()),
            watcher: Arc::new(VaultWatchCoordinator::default()),
            sessions: Mutex::new(HashMap::new()),
            session_policies: Mutex::new(HashMap::new()),
            connected_hosts: Mutex::new(HashSet::new()),
            vault_locks: Mutex::new(HashMap::new()),
            board_renders: Mutex::new(HashMap::new()),
            board_locks: Mutex::new(HashMap::new()),
            board_bridge_clients: Mutex::new(HashMap::new()),
            session_created_boards: Mutex::new(HashSet::new()),
        });
        engine.refresh_all_indexes()?;
        Ok(engine)
    }

    pub(crate) fn record_session_board_creation(
        &self,
        vault_id: &str,
        canonical_asset_rel: &str,
        host: &str,
        sid: &str,
    ) {
        if sid.is_empty() {
            return;
        }
        self.session_created_boards.lock().unwrap().insert((
            vault_id.to_string(),
            canonical_asset_rel.replace('\\', "/").to_lowercase(),
            host.to_string(),
            sid.to_string(),
        ));
    }

    /// Return true if `canonical_asset_rel` was created by `(host, sid)` (tracked in memory,
    /// persisted in SQLite `history` as `kind == "board_create"`, or staged in `pending_writes`
    /// as `op == "create_board"`).
    pub(crate) fn is_board_created_by_session(
        &self,
        vault_id: &str,
        note_path: &str,
        canonical_asset_rel: &str,
        host: &str,
        sid: &str,
    ) -> Result<bool> {
        if sid.is_empty() {
            return Ok(false);
        }
        let norm_rel = canonical_asset_rel.replace('\\', "/");
        if self.session_created_boards.lock().unwrap().contains(&(
            vault_id.to_string(),
            norm_rel.to_lowercase(),
            host.to_string(),
            sid.to_string(),
        )) {
            return Ok(true);
        }
        let expected_actor = format!("ai:{host}:{sid}");
        let hist = self.store.list_history_for_note(vault_id, note_path, 50)?;
        if hist.iter().any(|h| {
            h.kind == "board_create"
                && h.actor == expected_actor
                && h.asset_rel_path
                    .as_deref()
                    .is_some_and(|a| a.replace('\\', "/").eq_ignore_ascii_case(&norm_rel))
        }) {
            return Ok(true);
        }
        let pending = self.store.list_pending()?;
        if pending.iter().any(|pw| {
            pw.vault_id == vault_id
                && pw.op == "create_board"
                && pw.host_id == host
                && pw.session_id == sid
                && pw
                    .asset_rel_path
                    .as_deref()
                    .is_some_and(|a| a.replace('\\', "/").eq_ignore_ascii_case(&norm_rel))
        }) {
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn bytes_sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(crate) fn is_board_locked(&self, vault_id: &str, canonical_rel_path: &str) -> bool {
        let now = Instant::now();
        let key = (vault_id.to_string(), canonical_rel_path.replace('\\', "/").to_lowercase());
        let mut map = self.board_locks.lock().unwrap();
        if let Some(locks) = map.get_mut(&key) {
            locks.retain(|_, exp| *exp > now);
            if locks.is_empty() {
                map.remove(&key);
                return false;
            }
            return true;
        }
        false
    }

    pub(crate) fn has_live_board_bridge(&self) -> bool {
        let now = Instant::now();
        let mut map = self.board_bridge_clients.lock().unwrap();
        map.retain(|_, exp| *exp > now);
        !map.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn set_board_lock_with_ttl(
        &self,
        vault_id: &str,
        canonical_rel_path: &str,
        lock_id: &str,
        ttl: Duration,
    ) {
        let key = (vault_id.to_string(), canonical_rel_path.replace('\\', "/").to_lowercase());
        self.board_locks
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .insert(lock_id.to_string(), Instant::now() + ttl);
    }

    #[cfg(test)]
    pub(crate) fn set_board_bridge_with_ttl(&self, client_key: &str, ttl: Duration) {
        self.board_bridge_clients
            .lock()
            .unwrap()
            .insert(client_key.to_string(), Instant::now() + ttl);
    }

    /// Dispatch a silent offscreen Excalidraw render request to the connected desktop/web UI
    /// and wait for the validated `.excalidraw.png` bytes.
    pub(crate) async fn request_board_render(&self, payload: Value) -> Result<Vec<u8>> {
        let req_id = format!("br-{}", &uuid::Uuid::new_v4().to_string()[..12]);
        let (tx, rx) = oneshot::channel();
        self.board_renders.lock().unwrap().insert(req_id.clone(), tx);

        let has_bridge = self.has_live_board_bridge();
        let timeout_dur = if has_bridge {
            Duration::from_secs(20)
        } else {
            Duration::from_millis(2500)
        };

        self.hub.emit_event(json!({
            "type": "notes.boardRender",
            "reqId": req_id,
            "payload": payload,
        }));

        let res = tokio::time::timeout(timeout_dur, rx).await;
        self.board_renders.lock().unwrap().remove(&req_id);

        let b64 = match res {
            Ok(Ok(Ok(data))) => data,
            Ok(Ok(Err(msg))) => bail!("Whiteboard render failed: {msg}"),
            Ok(Err(_)) => bail!("Whiteboard render channel closed unexpectedly."),
            Err(_) => {
                if has_bridge {
                    bail!("Timed out waiting for Yi Console UI to render the updated whiteboard PNG.");
                } else {
                    bail!("Desktop/Web Yi Console UI is not currently open to render updated whiteboard PNGs. Open Yi Console and retry.");
                }
            }
        };

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| anyhow::anyhow!("Invalid base64 PNG from board renderer: {e}"))?;
        validate_board_png_size(&bytes)?;
        // Validate PNG + embedded Excalidraw scene before ever touching disk
        board::decode_excalidraw_png(&bytes)?;
        Ok(bytes)
    }

    fn vault_write_lock(&self, vault_id: &str) -> Arc<Mutex<()>> {
        let mut map = self.vault_locks.lock().unwrap();
        map.entry(vault_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn identity(&self) -> Identity {
        self.identity.clone()
    }

    /// Notify the hybrid vault watcher about an external or hook-triggered change so it runs
    /// a coalesced 200ms debounced delta refresh without waiting for the fallback interval.
    pub fn notify_vault_change(&self, vault_id: &str, rel_path: Option<String>) {
        self.watcher.notify_change(vault_id, rel_path);
    }

    /// Access the hybrid vault watch coordinator.
    pub fn watch_coordinator(&self) -> &Arc<VaultWatchCoordinator> {
        &self.watcher
    }

    pub fn start_watcher(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            let probe_interval = Duration::from_millis(DEFAULT_WATCH_PROBE_INTERVAL_MS);
            let mut ticker = tokio::time::interval(probe_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip the immediate t=0 tick right after startup `refresh_all_indexes`.
            ticker.tick().await;
            let mut last_probe = tokio::time::Instant::now();
            loop {
                let watcher = {
                    let Some(engine) = me.upgrade() else {
                        break;
                    };
                    engine.watcher.clone()
                };
                let triggered_by_event = tokio::select! {
                    ev = watcher.recv_notification() => {
                        if ev.is_none() {
                            break;
                        }
                        watcher.coalesce_burst().await;
                        true
                    }
                    _ = ticker.tick() => false,
                };
                let run_periodic_probe =
                    !triggered_by_event || last_probe.elapsed() >= probe_interval;
                if run_periodic_probe {
                    last_probe = tokio::time::Instant::now();
                }
                let Some(engine) = me.upgrade() else {
                    break;
                };
                let eng = engine.clone();
                let changed_vaults = tokio::task::spawn_blocking(move || {
                    let mut changed = Vec::new();
                    let mut seen = HashSet::new();
                    if triggered_by_event {
                        for vid in eng.poll_notified_changes() {
                            if seen.insert(vid.clone()) {
                                changed.push(vid);
                            }
                        }
                    }
                    if run_periodic_probe {
                        for vid in eng.poll_external_changes() {
                            if seen.insert(vid.clone()) {
                                changed.push(vid);
                            }
                        }
                    }
                    changed
                })
                .await
                .unwrap_or_default();
                for vid in changed_vaults {
                    engine.emit_changed("note", Some(&vid), None);
                }
            }
        });
    }

    /// Apply debounced explicit `notify_change` batches collected by the hybrid watcher.
    fn poll_notified_changes(&self) -> Vec<String> {
        let batches = self.watcher.take_all_pending_changes();
        if batches.is_empty() {
            return vec![];
        }
        let Ok(vaults) = self.store.list_vaults() else {
            let now = now_ms();
            for batch in batches {
                self.watcher.requeue_coalesced_change(batch, now);
            }
            return vec![];
        };
        let now = now_ms();
        let mut changed = Vec::new();
        for batch in batches {
            let Some(v) = vaults
                .iter()
                .find(|v| v.id == batch.vault_id && v.available)
            else {
                continue;
            };
            let prev = {
                let g = self.indexes.read().unwrap();
                g.get(&v.id).cloned()
            };
            match self
                .watcher
                .apply_coalesced_change(v, prev.as_deref(), &batch, now)
            {
                Ok((VaultPollOutcome::Changed { .. }, Some(fresh))) => {
                    self.commit_vault_index(&v.id, fresh);
                    changed.push(v.id.clone());
                }
                Ok(_) => {}
                Err(_) => {
                    self.watcher.requeue_coalesced_change(batch, now);
                }
            }
        }
        changed
    }

    /// Hybrid external-change check: uses lightweight directory-mtime probes on every tick
    /// (skipping full file walks whenever unchanged) plus deterministic 30s fallback reconciliation.
    fn poll_external_changes(&self) -> Vec<String> {
        let Ok(vaults) = self.store.list_vaults() else {
            return vec![];
        };
        let now = now_ms();
        let mut changed = Vec::new();
        for v in vaults {
            if !v.available {
                continue;
            }
            let prev = {
                let g = self.indexes.read().unwrap();
                g.get(&v.id).cloned()
            };
            if let Ok((VaultPollOutcome::Changed { .. }, Some(fresh))) =
                self.watcher.poll_vault(&v, prev.as_deref(), now)
            {
                self.commit_vault_index(&v.id, fresh);
                changed.push(v.id);
            }
        }
        changed
    }

    fn sync_vault_search_index(&self, vault_id: &str) {
        // Serialize search-db updates and always re-snapshot the latest `Arc<VaultIndex>` so
        // concurrent refreshes/removals can never apply an older snapshot over a newer one.
        let _guard = self.search_sync_mu.lock().unwrap();
        let latest = {
            let g = self.indexes.read().unwrap();
            g.get(vault_id).cloned()
        };
        let res = match latest {
            Some(arc) => self.search_db.sync_vault(vault_id, &arc),
            None => self.search_db.remove_vault(vault_id),
        };
        if let Err(e) = res {
            eprintln!("[yi-notes] search index sync failed for vault {vault_id}: {e:#}");
        }
    }

    fn commit_vault_index(&self, vault_id: &str, idx: VaultIndex) {
        let arc = Arc::new(idx);
        self.indexes
            .write()
            .unwrap()
            .insert(vault_id.to_string(), arc);
        self.sync_vault_search_index(vault_id);
    }

    pub fn refresh_all_indexes(&self) -> Result<()> {
        let vaults = self.store.list_vaults()?;
        let existing: HashMap<String, Arc<VaultIndex>> = self.indexes.read().unwrap().clone();
        let now = now_ms();
        let mut map = HashMap::new();
        for v in vaults {
            if v.available {
                let prev = existing.get(&v.id).map(Arc::as_ref);
                let pre_fp = probe_dir_mtimes(&v);
                if let Ok(idx) = VaultIndex::scan_incremental(&v, prev, &[]) {
                    self.watcher.record_vault_synced_with_fp(&v.id, pre_fp, now);
                    map.insert(v.id, Arc::new(idx));
                }
            }
        }
        let vault_ids: Vec<String> = map.keys().cloned().collect();
        *self.indexes.write().unwrap() = map;
        for vid in vault_ids {
            self.sync_vault_search_index(&vid);
        }
        Ok(())
    }

    pub(crate) fn refresh_vault(&self, vault: &VaultConfig) -> Result<()> {
        self.refresh_vault_paths(vault, &[])
    }

    pub(crate) fn refresh_vault_paths(
        &self,
        vault: &VaultConfig,
        force_reparse: &[&str],
    ) -> Result<()> {
        let prev = {
            let g = self.indexes.read().unwrap();
            g.get(&vault.id).cloned()
        };
        let pre_fp = probe_dir_mtimes(vault);
        let idx = VaultIndex::scan_incremental(vault, prev.as_deref(), force_reparse)?;
        self.commit_vault_index(&vault.id, idx);
        self.watcher
            .record_vault_synced_with_fp(&vault.id, pre_fp, now_ms());
        Ok(())
    }

    /// Force a full disk rescan without reusing any cached `VaultIndex` entries.
    pub(crate) fn refresh_vault_full(&self, vault: &VaultConfig) -> Result<()> {
        let pre_fp = probe_dir_mtimes(vault);
        let idx = VaultIndex::scan(vault)?;
        self.commit_vault_index(&vault.id, idx);
        self.watcher
            .record_vault_synced_with_fp(&vault.id, pre_fp, now_ms());
        Ok(())
    }

    pub(crate) fn resolve_vault(&self, vault_id: Option<&str>) -> Result<VaultConfig> {
        let vaults = self.store.list_vaults()?;
        if let Some(id) = vault_id.filter(|s| !s.trim().is_empty()) {
            if let Some(v) = vaults.into_iter().find(|v| v.id == id) {
                return Ok(v);
            }
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.vaultNotFound",
                format!("Vault not found: {id}"),
            ));
        }
        let settings = self.store.get_settings()?;
        if let Some(active) = settings.active_vault_id {
            if let Some(v) = vaults.iter().find(|v| v.id == active) {
                return Ok(v.clone());
            }
        }
        vaults
            .into_iter()
            .next()
            .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "notes.vaultNotFound", "No vault configured").into())
    }

    pub(crate) fn emit_changed(&self, kind: &str, vault_id: Option<&str>, path: Option<&str>) {
        self.hub.emit_event(json!({
            "type": "notes.changed",
            "kind": kind,
            "vaultId": vault_id,
            "path": path,
        }));
    }

    pub(crate) fn emit_activity(
        &self,
        host_id: &str,
        session_id: &str,
        action: &str,
        vault_id: &str,
        path: &str,
        title: &str,
        summary: &str,
        undo_id: Option<&str>,
        pending_id: Option<&str>,
    ) {
        self.hub.emit_event(json!({
            "type": "notes.activity",
            "hostId": host_id,
            "sessionId": session_id,
            "action": action,
            "vaultId": vault_id,
            "path": path,
            "title": title,
            "summary": summary,
            "undoId": undo_id,
            "pendingId": pending_id,
            "ts": now_ms(),
        }));
    }

    pub(crate) fn has_observed_session(&self, host: &str, sid: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .contains_key(&(host.to_string(), sid.to_string()))
    }

    pub(crate) fn session_mode_state(
        &self,
        host: &str,
        sid: &str,
        hint_perm: Option<&str>,
        hint_review: Option<bool>,
    ) -> SessionModeState {
        let observed = self
            .sessions
            .lock()
            .unwrap()
            .get(&(host.to_string(), sid.to_string()))
            .cloned();
        if hint_review == Some(true)
            || observed.as_ref().is_some_and(|s| s.read_only_review)
        {
            return SessionModeState::ReadOnlyReview;
        }
        if let Some(p) = hint_perm {
            return if p.eq_ignore_ascii_case("plan") {
                SessionModeState::Plan
            } else {
                SessionModeState::Normal
            };
        }
        if let Some(s) = observed {
            return if s.permission_mode.eq_ignore_ascii_case("plan") {
                SessionModeState::Plan
            } else {
                SessionModeState::Normal
            };
        }
        if hint_review == Some(false) {
            return SessionModeState::Normal;
        }
        // Fail closed for unknown sessions on a live connected host until session state is hydrated
        if !sid.is_empty()
            && (self.connected_hosts.lock().unwrap().contains(host) || self.hub.connected(host))
        {
            return SessionModeState::UnknownLiveHost;
        }
        SessionModeState::Normal
    }

    #[allow(dead_code)]
    pub(crate) fn session_is_readonly(
        &self,
        host: &str,
        sid: &str,
        hint_perm: Option<&str>,
        hint_review: Option<bool>,
    ) -> bool {
        !matches!(
            self.session_mode_state(host, sid, hint_perm, hint_review),
            SessionModeState::Normal
        )
    }

    /// Fetch `session.list` from a connected host to hydrate session permission/review metadata.
    pub async fn sync_host_sessions(&self, host: &str) -> bool {
        let Ok(list) = self.hub.host_rpc(host, "session.list", json!({})).await else {
            return false;
        };
        let mut sessions = self.sessions.lock().unwrap();
        for s in list.as_array().into_iter().flatten() {
            if let Some(sid) = s["id"].as_str() {
                let title = s["title"].as_str().unwrap_or("").to_string();
                let tool = extract_session_agent(s);
                let perm = s["permissionMode"].as_str().unwrap_or("").to_string();
                let read_only_review = is_read_only_session_json(s);
                sessions.insert(
                    (host.to_string(), sid.to_string()),
                    ObservedSession {
                        title: title.clone(),
                        tool: tool.clone(),
                        permission_mode: perm,
                        read_only_review,
                    },
                );
                if !title.is_empty() || !tool.is_empty() {
                    let _ = self.store.update_session_snapshot(host, sid, &title, &tool);
                }
            }
        }
        true
    }

    /// Explicit per-session write policy override (e.g. Notes AI side chat using "confirm" or "direct").
    pub(crate) fn session_write_policy(&self, host: &str, sid: &str) -> Option<String> {
        self.session_policies
            .lock()
            .unwrap()
            .get(&(host.to_string(), sid.to_string()))
            .cloned()
    }

    pub fn observe(&self, host: &str, method: &str, params: &Value) {
        if method == "session.removed" {
            if let Some(sid) = params["sessionId"].as_str() {
                self.sessions.lock().unwrap().remove(&(host.to_string(), sid.to_string()));
                self.session_policies.lock().unwrap().remove(&(host.to_string(), sid.to_string()));
                if let Ok(n) = self.store.remove_links_for_session(host, sid) {
                    if n > 0 {
                        self.emit_changed("links", None, None);
                    }
                }
            }
        } else if method == "session.updated" {
            let s = params.get("session").filter(|v| v.is_object()).unwrap_or(params);
            if let Some(sid) = s["id"].as_str() {
                let title = s["title"].as_str().unwrap_or("").to_string();
                let tool = extract_session_agent(s);
                let perm = s["permissionMode"].as_str().unwrap_or("").to_string();
                let read_only_review = is_read_only_session_json(s);
                self.sessions.lock().unwrap().insert(
                    (host.to_string(), sid.to_string()),
                    ObservedSession {
                        title: title.clone(),
                        tool: tool.clone(),
                        permission_mode: perm,
                        read_only_review,
                    },
                );
                if !title.is_empty() || !tool.is_empty() {
                    let _ = self.store.update_session_snapshot(host, sid, &title, &tool);
                }
            }
        }
    }

    pub fn host_status(self: &Arc<Self>, host: &str, status: &Value) {
        let st = status["status"].as_str().unwrap_or("");
        if st == "connected" {
            self.connected_hosts.lock().unwrap().insert(host.to_string());
            let me = self.clone();
            let host_owned = host.to_string();
            tokio::spawn(async move {
                let _ = me.sync_host_sessions(&host_owned).await;
            });
        } else if matches!(st, "disconnected" | "error" | "removed") {
            self.connected_hosts.lock().unwrap().remove(host);
            self.sessions.lock().unwrap().retain(|(h, _), _| h != host);
        }
    }

    // ---- Command dispatch ----

    pub async fn command(self: &Arc<Self>, cmd: &str, args: Value) -> Result<Value> {
        if cmd == "notes.assetStream" {
            return self.cmd_asset_stream(args).await;
        }
        let me = self.clone();
        let cmd_owned = cmd.to_string();
        tokio::task::spawn_blocking(move || me.command_sync(&cmd_owned, args)).await?
    }

    fn command_sync(&self, cmd: &str, args: Value) -> Result<Value> {
        match cmd {
            "notes.bootstrap" => self.cmd_bootstrap(),
            "notes.vaults.add" => self.cmd_vault_add(&args),
            "notes.vaults.remove" => self.cmd_vault_remove(&args),
            "notes.list" => self.cmd_list(&args),
            "notes.get" => self.cmd_get(&args),
            "notes.save" => self.cmd_save(&args, "user"),
            "notes.create" => self.cmd_create(&args, "user"),
            "notes.folder.create" => self.cmd_folder_create(&args),
            "notes.folder.rename" => self.cmd_folder_rename(&args),
            "notes.folder.delete" => self.cmd_folder_delete(&args),
            "notes.duplicate" => self.cmd_duplicate(&args),
            "notes.graph" => self.cmd_graph(&args),
            "notes.graph.getPrefs" => self.cmd_graph_get_prefs(&args),
            "notes.graph.savePrefs" => self.cmd_graph_save_prefs(&args),
            "notes.daily" => self.cmd_daily(&args),
            "notes.rename" => self.cmd_rename(&args),
            "notes.delete" => self.cmd_delete(&args, "user"),
            "notes.restore" => self.cmd_restore(&args),
            "notes.trash.empty" => self.cmd_trash_empty(&args),
            "notes.toggleCheck" => self.cmd_toggle_check(&args, "user"),
            "notes.search" => self.cmd_search(&args),
            "notes.pdf.indexText" => self.cmd_pdf_index_text(&args),
            "notes.anchors" => self.cmd_anchors(&args),
            "notes.searchBlocks" => self.cmd_search_blocks(&args),
            "notes.ensureBlockId" => self.cmd_ensure_block_id(&args, "user"),
            "notes.mentions" => self.cmd_mentions(&args),
            "notes.resolveEmbed" => self.cmd_resolve_embed(&args),
            "notes.assetChunk" => self.cmd_asset_chunk(&args),
            "notes.bookmarks.list" => self.cmd_bookmarks_list(&args),
            "notes.bookmarks.add" => self.cmd_bookmarks_add(&args),
            "notes.bookmarks.update" => self.cmd_bookmarks_update(&args),
            "notes.bookmarks.reorder" => self.cmd_bookmarks_reorder(&args),
            "notes.bookmarks.remove" => self.cmd_bookmarks_remove(&args),
            "notes.bookmarks.reimportObsidian" => self.cmd_bookmarks_reimport_obsidian(&args),
            "notes.notebookOutput" => self.cmd_notebook_output(&args),
            "notes.notebook.exportMarkdown" => self.cmd_notebook_export_markdown(&args),
            "notes.uploadAsset" => self.cmd_upload_asset(&args),
            "notes.asset" => self.cmd_read_asset(&args),
            "notes.boardRenderResult" => self.cmd_board_render_result(&args),
            "notes.boardLock" => self.cmd_board_lock(&args),
            "notes.boardBridgeReady" => self.cmd_board_bridge_ready(&args),
            "notes.links.list" => self.cmd_links_list(&args),
            "notes.links.add" => self.cmd_links_add(&args),
            "notes.links.remove" => self.cmd_links_remove(&args),
            "notes.history.list" => self.cmd_history_list(&args),
            "notes.history.restore" => self.cmd_history_restore(&args),
            "notes.undo" => self.cmd_undo(&args),
            "notes.resolvePending" => self.cmd_resolve_pending(&args),
            "notes.pending.list" => self.cmd_pending_list(&args),
            "notes.sessionPolicy.set" => self.cmd_session_policy_set(&args),
            "notes.settings.set" => self.cmd_settings_set(&args),
            "notes.mcpSpec" => self.cmd_mcp_spec(),
            _ => Err(AppError::method_not_found(cmd).into()),
        }
    }

    fn cmd_bootstrap(&self) -> Result<Value> {
        let vaults = self.store.list_vaults()?;
        let mut settings = self.store.get_settings()?;
        let active_id = settings
            .active_vault_id
            .clone()
            .filter(|id| vaults.iter().any(|v| v.id == *id))
            .or_else(|| vaults.first().map(|v| v.id.clone()))
            .unwrap_or_else(|| "default".into());
        settings.active_vault_id = Some(active_id.clone());

        let pending = self.store.list_pending()?;
        let (total_notes, active_todos) = {
            let g = self.indexes.read().unwrap();
            let mut total = 0usize;
            let mut todos = 0usize;
            for idx in g.values() {
                total += idx.notes.len();
                todos += idx
                    .notes
                    .values()
                    .filter(|n| matches!(n.meta.status.as_deref(), Some("todo" | "in_progress" | "in_review")))
                    .count();
            }
            (total, todos)
        };
        let mcp_spec = if settings.mcp_enabled {
            Some(mcp::client_mcp_spec(&self.identity.client_id, &settings))
        } else {
            None
        };
        Ok(json!({
            "vaults": vaults,
            "activeVaultId": active_id,
            "settings": settings,
            "pending": pending,
            "totalNotes": total_notes,
            "activeTodos": active_todos,
            "clientId": self.identity.client_id,
            "mcpSpec": mcp_spec,
        }))
    }

    fn cmd_mcp_spec(&self) -> Result<Value> {
        let settings = self.store.get_settings()?;
        if !settings.mcp_enabled {
            return Ok(Value::Null);
        }
        Ok(serde_json::to_value(mcp::client_mcp_spec(
            &self.identity.client_id,
            &settings,
        ))?)
    }

    fn cmd_vault_add(&self, args: &Value) -> Result<Value> {
        let root_raw = req_str(args, "rootPath")?;
        let root = PathBuf::from(root_raw.trim());
        if !root.is_dir() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.vaultDirNotFound",
                format!("Directory does not exist: {}", root.display()),
            ));
        }
        let canon = canonical_display(&root);
        let existing = self.store.list_vaults()?;
        if let Some(found) = existing.iter().find(|v| v.root_path.eq_ignore_ascii_case(&canon)) {
            return Ok(serde_json::to_value(found)?);
        }
        let name = args["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                Path::new(&canon)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Vault")
                    .to_string()
            });
        let (daily_folder, daily_format, attachment_folder) = sniff_obsidian_prefs(&root);
        let v = VaultConfig {
            id: format!("v-{}", &uuid::Uuid::new_v4().to_string()[..8]),
            name,
            root_path: canon,
            is_default: false,
            daily_folder,
            daily_format,
            attachment_folder,
            created_at: now_ms(),
            is_obsidian: root.join(".obsidian").is_dir(),
            available: true,
        };
        self.store.insert_vault(&v)?;
        self.refresh_vault(&v)?;
        let mut settings = self.store.get_settings()?;
        settings.active_vault_id = Some(v.id.clone());
        self.store.save_settings(&settings)?;
        self.emit_changed("vault", Some(&v.id), None);
        Ok(serde_json::to_value(v)?)
    }

    fn cmd_vault_remove(&self, args: &Value) -> Result<Value> {
        let id = req_str(args, "vaultId")?;
        let removed = self.store.remove_vault(&id)?;
        if !removed {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.cannotRemoveDefaultVault",
                "Default vault cannot be removed",
            ));
        }
        self.indexes.write().unwrap().remove(&id);
        self.watcher.remove_vault(&id);
        self.sync_vault_search_index(&id);
        let mut settings = self.store.get_settings()?;
        let mut settings_dirty = false;
        if settings.active_vault_id.as_deref() == Some(id.as_str()) {
            settings.active_vault_id = Some("default".into());
            settings_dirty = true;
        }
        if settings.artifact_vault_id.as_deref() == Some(id.as_str()) {
            settings.artifact_vault_id = None;
            settings_dirty = true;
        }
        if settings_dirty {
            self.store.save_settings(&settings)?;
        }
        self.emit_changed("vault", Some(&id), None);
        Ok(json!({ "removed": true }))
    }

    pub(crate) fn cmd_list(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        if args["refresh"].as_bool().unwrap_or(false) {
            self.refresh_vault_full(&vault)?;
        }
        let links = self.store.links_for_vault(&vault.id)?;
        let mut links_by_path: HashMap<String, Vec<NoteSessionLink>> = HashMap::new();
        for l in links {
            links_by_path.entry(l.rel_path.clone()).or_default().push(l);
        }

        let folder_filter = args["folder"].as_str().map(|s| s.trim().trim_matches('/').to_string());
        let status_filter = args["status"].as_str().map(|s| s.trim().to_string());
        let tag_filter = args["tag"].as_str().map(|s| s.trim().trim_start_matches('#').to_string());
        let project_filter = args["project"].as_str().map(|s| s.trim().to_string());
        let pinned_only = args["pinnedOnly"].as_bool().unwrap_or(false);
        let todos_only = args["todosOnly"].as_bool().unwrap_or(false);
        let inbox_only = args["inboxOnly"].as_bool().unwrap_or(false);
        let trash = args["trash"].as_bool().unwrap_or(false);
        let sort = args["sort"].as_str().unwrap_or("updated");

        let g = self.indexes.read().unwrap();
        let Some(idx) = g.get(&vault.id) else {
            return Ok(json!({
                "vault": vault,
                "notes": [],
                "folders": [],
                "tags": [],
                "projects": [],
                "counts": { "all": 0, "todos": 0, "pinned": 0, "inbox": 0, "trash": 0 }
            }));
        };

        let mut list: Vec<NoteMeta> = if trash {
            idx.trash.values().cloned().collect()
        } else {
            idx.notes
                .values()
                .filter_map(|n| {
                    let m = &n.meta;
                    if let Some(ref f) = folder_filter {
                        if !f.is_empty() && m.folder != *f && !m.folder.starts_with(&format!("{f}/")) {
                            return None;
                        }
                    }
                    if let Some(ref st) = status_filter {
                        if !st.is_empty() && m.status.as_deref() != Some(st.as_str()) {
                            return None;
                        }
                    }
                    if let Some(ref tg) = tag_filter {
                        if !tg.is_empty() && !m.tags.iter().any(|x| x.eq_ignore_ascii_case(tg)) {
                            return None;
                        }
                    }
                    if let Some(ref pr) = project_filter {
                        if !pr.is_empty() && m.project.as_deref() != Some(pr.as_str()) {
                            return None;
                        }
                    }
                    if pinned_only && !m.pinned {
                        return None;
                    }
                    if todos_only && !matches!(m.status.as_deref(), Some("todo" | "in_progress" | "in_review")) {
                        return None;
                    }
                    if inbox_only && (m.project.is_some() || (!m.folder.is_empty() && !m.folder.eq_ignore_ascii_case("Inbox"))) {
                        return None;
                    }
                    let mut cloned = m.clone();
                    if let Some(s) = links_by_path.get(&cloned.path) {
                        cloned.sessions = s.clone();
                    }
                    Some(cloned)
                })
                .collect()
        };

        match sort {
            "created" => list.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.created_at.cmp(&a.created_at))),
            "title" => list.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))),
            _ => list.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.updated_at.cmp(&a.updated_at))),
        }

        let all_cnt = idx.notes.len();
        let todos_cnt = idx
            .notes
            .values()
            .filter(|n| matches!(n.meta.status.as_deref(), Some("todo" | "in_progress" | "in_review")))
            .count();
        let pinned_cnt = idx.notes.values().filter(|n| n.meta.pinned).count();
        let inbox_cnt = idx
            .notes
            .values()
            .filter(|n| n.meta.project.is_none() && (n.meta.folder.is_empty() || n.meta.folder.eq_ignore_ascii_case("Inbox")))
            .count();
        let trash_cnt = idx.trash.len();

        Ok(json!({
            "vault": vault,
            "notes": list,
            "folders": idx.folder_tree(),
            "tags": idx.tag_counts(),
            "projects": idx.project_counts(),
            "counts": {
                "all": all_cnt,
                "todos": todos_cnt,
                "pinned": pinned_cnt,
                "inbox": inbox_cnt,
                "trash": trash_cnt,
            }
        }))
    }

    pub(crate) fn cmd_get(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let path = ensure_note_path(&req_str(args, "path")?)?;
        let include_full_raw = args["includeFullRaw"].as_bool().unwrap_or(false);
        let max_inline = if include_full_raw {
            0
        } else {
            args["maxInlineOutputBytes"]
                .as_u64()
                .map(|n| n as usize)
                .unwrap_or(notebook::INLINE_OUTPUT_THRESHOLD)
        };
        let include_pending_create = args["includePendingCreate"].as_bool().unwrap_or(false);
        let include_unlinked_mentions = args["includeUnlinkedMentions"].as_bool().unwrap_or(true);
        let sessions = self.store.links_for_note(&vault.id, &path)?;
        let detail_res = {
            let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
            let empty = VaultIndex::default();
            let idx = idx_arc.as_deref().unwrap_or(&empty);
            idx.detail_with_opts(
                &vault,
                &path,
                sessions,
                Some(max_inline),
                include_unlinked_mentions,
            )
        };
        match detail_res {
            Ok(detail) => Ok(serde_json::to_value(detail)?),
            Err(err) => {
                let is_not_found = err
                    .downcast_ref::<AppError>()
                    .is_some_and(|ae| ae.code == error_codes::NOT_FOUND);
                if is_not_found && include_pending_create {
                    if let Some(pw) = self.store.list_pending()?.into_iter().find(|p| {
                        p.vault_id == vault.id && p.rel_path == path && p.op == "create"
                    }) {
                        let raw = pw.proposed_raw.as_deref().unwrap_or("");
                        let synth = {
                            let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
                            let empty = VaultIndex::default();
                            let idx = idx_arc.as_deref().unwrap_or(&empty);
                            idx.synthetic_detail(
                                &vault.id,
                                &path,
                                raw,
                                pw.created_at,
                                vec![],
                                Some(max_inline),
                            )?
                        };
                        let mut val = serde_json::to_value(synth)?;
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("pendingCreate".into(), serde_json::to_value(&pw)?);
                        }
                        return Ok(val);
                    }
                }
                Err(err)
            }
        }
    }

    pub(crate) fn cmd_create(&self, args: &Value, actor: &str) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        self.create_locked(&vault, args, actor)
    }

    /// Create a new note or notebook at `desired_rel` (falling back to numeric suffix only if a
    /// concurrent write claimed that exact path before the vault lock was acquired).
    pub(crate) fn create_at_exact_path(
        &self,
        vault: &VaultConfig,
        desired_rel: &str,
        raw: &str,
        actor: &str,
    ) -> Result<Value> {
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let clean = ensure_note_path(desired_rel)?;
        let is_nb = notebook::is_notebook_path(&clean);
        let ext = ext_for_path(&clean);
        let root = Path::new(&vault.root_path);

        let mut candidate = clean.clone();
        let mut target_full = resolve_in_vault(root, &candidate, false)?;
        if target_full.exists() {
            let (folder, file_name) = match clean.rsplit_once('/') {
                Some((f, n)) => (f, n),
                None => ("", clean.as_str()),
            };
            let stem = strip_note_ext(file_name);
            let mut n = 2usize;
            loop {
                let next = if folder.is_empty() {
                    format!("{stem} {n}.{ext}")
                } else {
                    format!("{folder}/{stem} {n}.{ext}")
                };
                let p = resolve_in_vault(root, &next, false)?;
                if !p.exists() {
                    candidate = next;
                    target_full = p;
                    break;
                }
                n += 1;
            }
        }

        let final_raw = if is_nb {
            if raw.len() > notebook::MAX_NOTEBOOK_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.notebookTooLarge",
                    "Notebook exceeds 20 MiB size limit",
                ));
            }
            let validated = notebook::rehydrate_outputs_from_disk(raw, None)?;
            if validated.len() > notebook::MAX_NOTEBOOK_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.notebookTooLarge",
                    "Notebook exceeds 20 MiB size limit",
                ));
            }
            validated
        } else if canvas::is_canvas_path(&candidate) {
            let normalized = canvas::validate_and_normalize_canvas(raw)?;
            let cycle = {
                let g = self.indexes.read().unwrap();
                g.get(&vault.id)
                    .and_then(|idx| canvas::detect_canvas_cycle(idx, &candidate, &normalized))
            };
            if let Some(chain) = cycle {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.canvasCycle",
                    format!("Canvas file card cycle detected: {}", chain.join(" -> ")),
                ));
            }
            normalized
        } else {
            if raw.len() > MAX_NOTE_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.tooLarge",
                    "Note exceeds 2 MiB size limit",
                ));
            }
            raw.to_string()
        };

        atomic_write(&target_full, final_raw.as_bytes())?;
        let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let hist_after = if is_nb {
            notebook::strip_outputs_for_history(&final_raw)
        } else {
            final_raw
        };
        let _ = self.store.push_history(&HistoryEntry {
            undo_id: undo_id.clone(),
            vault_id: vault.id.clone(),
            kind: "create".into(),
            rel_path: candidate.clone(),
            from_path: None,
            before_raw: None,
            after_raw: Some(hist_after),
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: actor.to_string(),
            created_at: now_ms(),
        });
        if is_nb {
            self.trim_notebook_history(&vault.id, &candidate);
        }

        let detail = self.get_detail_after_refresh(vault, &candidate, vec![])?;
        self.emit_changed("note", Some(&vault.id), Some(&candidate));
        Ok(json!({ "note": detail, "created": true, "undoId": undo_id }))
    }

    fn create_locked(&self, vault: &VaultConfig, args: &Value, actor: &str) -> Result<Value> {
        let folder = normalize_folder(args["folder"].as_str().unwrap_or(""))?;
        let title_raw = args["title"].as_str().unwrap_or("Untitled").trim();
        let requested_kind = args["docKind"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_nb = match requested_kind {
            Some("notebook") => true,
            Some(_) => false,
            None => notebook::is_notebook_path(title_raw),
        };
        let is_html = !is_nb
            && match requested_kind {
                Some("html") => true,
                Some(_) => false,
                None => html::is_html_path(title_raw),
            };
        let is_canvas = !is_nb
            && !is_html
            && match requested_kind {
                Some("canvas") => true,
                Some(_) => false,
                None => canvas::is_canvas_path(title_raw),
            };
        let ext = if is_nb {
            "ipynb"
        } else if is_html {
            "html"
        } else if is_canvas {
            "canvas"
        } else {
            "md"
        };
        let title_for_stem = if is_nb {
            notebook::strip_notebook_ext(title_raw)
        } else if is_html {
            html::strip_html_ext(title_raw)
        } else if is_canvas {
            canvas::strip_canvas_ext(title_raw)
        } else {
            title_raw
        };
        let stem = sanitize_filename(if title_for_stem.is_empty() { "Untitled" } else { title_for_stem });
        let open_if_exists = args["openIfExists"].as_bool().unwrap_or(false);

        let root = Path::new(&vault.root_path);
        let mut candidate = if folder.is_empty() {
            format!("{stem}.{ext}")
        } else {
            format!("{folder}/{stem}.{ext}")
        };

        let full = resolve_in_vault(root, &candidate, false)?;
        if full.exists() {
            if open_if_exists {
                let sessions = self.store.links_for_note(&vault.id, &candidate)?;
                let detail = self.get_detail_after_refresh(vault, &candidate, sessions)?;
                return Ok(json!({ "note": detail, "created": false }));
            }
            // Avoid overwriting existing note by appending numeric suffix
            let mut n = 2usize;
            loop {
                let next = if folder.is_empty() {
                    format!("{stem} {n}.{ext}")
                } else {
                    format!("{folder}/{stem} {n}.{ext}")
                };
                let p = resolve_in_vault(root, &next, false)?;
                if !p.exists() {
                    candidate = next;
                    break;
                }
                n += 1;
            }
        }

        let target_full = resolve_in_vault(root, &candidate, false)?;
        let raw = if is_nb {
            let mut nb_raw = if let Some(raw_override) = args["raw"].as_str() {
                if raw_override.len() > notebook::MAX_NOTEBOOK_BYTES {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.notebookTooLarge",
                        "Notebook exceeds 20 MiB size limit",
                    ));
                }
                notebook::rehydrate_outputs_from_disk(raw_override, None)?
            } else {
                let cells = args["cells"].as_array().cloned().unwrap_or_default();
                let kernel_lang = args["kernelLang"].as_str().or_else(|| args["kernel_lang"].as_str());
                notebook::build_notebook_json(&cells, kernel_lang, args["properties"].as_object())?
            };
            if args["raw"].is_string() {
                if let Some(props_obj) = args["properties"].as_object() {
                    if !props_obj.is_empty() {
                        nb_raw = notebook::apply_notebook_properties(&nb_raw, props_obj, false)?;
                    }
                }
            }
            if nb_raw.len() > notebook::MAX_NOTEBOOK_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.notebookTooLarge",
                    "Notebook exceeds 20 MiB size limit",
                ));
            }
            nb_raw
        } else if is_html {
            let html_raw = args["html"]
                .as_str()
                .or_else(|| args["raw"].as_str())
                .or_else(|| args["body"].as_str())
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| html::default_html_template(if title_for_stem.is_empty() { "Untitled HTML" } else { title_for_stem }));
            if html_raw.len() > html::MAX_HTML_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.tooLarge",
                    "HTML artifact exceeds 2 MiB size limit",
                ));
            }
            html_raw
        } else if is_canvas {
            let canvas_raw = if let Some(raw_override) = args["raw"].as_str().filter(|s| !s.trim().is_empty()) {
                canvas::validate_and_normalize_canvas(raw_override)?
            } else if args["nodes"].is_array() || args["edges"].is_array() {
                let nodes = args["nodes"].as_array().cloned().unwrap_or_default();
                let edges = args["edges"].as_array().cloned().unwrap_or_default();
                canvas::build_canvas_json(&nodes, &edges)?
            } else {
                canvas::default_canvas_json()
            };
            let cycle = {
                let g = self.indexes.read().unwrap();
                g.get(&vault.id)
                    .and_then(|idx| canvas::detect_canvas_cycle(idx, &candidate, &canvas_raw))
            };
            if let Some(chain) = cycle {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.canvasCycle",
                    format!("Canvas file card cycle detected: {}", chain.join(" -> ")),
                ));
            }
            canvas_raw
        } else {
            let body = args["body"].as_str().unwrap_or("");
            let mut md_raw = if let Some(raw_override) = args["raw"].as_str() {
                raw_override.to_string()
            } else {
                body.to_string()
            };

            if let Some(props_obj) = args["properties"].as_object() {
                if !props_obj.is_empty() {
                    if let Err(msg) = validate_property_keys(props_obj) {
                        bail!(AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidPropertyKey", msg));
                    }
                    md_raw = apply_properties(&md_raw, props_obj, false);
                }
            }
            if md_raw.len() > MAX_NOTE_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.tooLarge",
                    "Note exceeds 2 MiB size limit",
                ));
            }
            md_raw
        };

        atomic_write(&target_full, raw.as_bytes())?;
        let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let hist_after = if is_nb {
            notebook::strip_outputs_for_history(&raw)
        } else {
            raw
        };
        let _ = self.store.push_history(&HistoryEntry {
            undo_id: undo_id.clone(),
            vault_id: vault.id.clone(),
            kind: "create".into(),
            rel_path: candidate.clone(),
            from_path: None,
            before_raw: None,
            after_raw: Some(hist_after),
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: actor.to_string(),
            created_at: now_ms(),
        });
        if is_nb {
            self.trim_notebook_history(&vault.id, &candidate);
        }

        let detail = self.get_detail_after_refresh(vault, &candidate, vec![])?;
        self.emit_changed("note", Some(&vault.id), Some(&candidate));
        Ok(json!({ "note": detail, "created": true, "undoId": undo_id }))
    }

    fn cmd_folder_create(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let raw_path = args["path"]
            .as_str()
            .or_else(|| args["folder"].as_str())
            .unwrap_or("");
        let clean = normalize_folder(raw_path)?;
        if clean.is_empty() {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                "Folder path cannot be empty",
            ));
        }
        if clean.split('/').any(|seg| seg.starts_with('.')) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                "Hidden folder names starting with '.' are not allowed",
            ));
        }
        let full = resolve_in_vault(Path::new(&vault.root_path), &clean, false)?;
        if full.is_file() {
            bail!(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "notes.alreadyExists",
                format!("A file already exists at: {clean}"),
            ));
        }
        let created = !full.is_dir();
        std::fs::create_dir_all(&full)?;
        self.refresh_vault(&vault)?;
        self.emit_changed("folder", Some(&vault.id), Some(&clean));
        Ok(json!({ "folder": clean, "created": created }))
    }

    fn cmd_folder_rename(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let from_raw = req_str(args, "fromPath")?;
        let to_raw = req_str(args, "toPath")?;
        let from_folder = normalize_folder(&from_raw)?;
        let to_folder = normalize_folder(&to_raw)?;
        let update_links = args["updateLinks"].as_bool().unwrap_or(true);
        if from_folder.is_empty() || to_folder.is_empty() {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                "Folder path cannot be empty",
            ));
        }
        if from_folder.split('/').any(|s| s.starts_with('.')) || to_folder.split('/').any(|s| s.starts_with('.')) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                "Hidden folder names starting with '.' are not allowed",
            ));
        }
        if from_folder == to_folder {
            return Ok(json!({
                "fromFolder": from_folder,
                "toFolder": to_folder,
                "movedNotes": 0,
                "updatedLinks": 0,
            }));
        }
        let from_low = from_folder.to_ascii_lowercase();
        let to_low = to_folder.to_ascii_lowercase();
        if to_low.starts_with(&format!("{from_low}/")) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.folderIntoSelf",
                "Cannot move a folder inside itself",
            ));
        }
        let root = Path::new(&vault.root_path);
        let from_full = resolve_in_vault(root, &from_folder, false)?;
        let to_full = resolve_in_vault(root, &to_folder, false)?;
        if !from_full.is_dir() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.folderNotFound",
                format!("Folder not found: {from_folder}"),
            ));
        }
        let case_only = from_low == to_low;
        let same_entry = case_only && to_full.exists() && is_same_fs_entry(&from_full, &to_full);
        if to_full.exists() && !same_entry {
            bail!(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "notes.folderAlreadyExists",
                format!("A folder or file already exists at: {to_folder}"),
            ));
        }

        // Snapshot notes inside `from_folder` before renaming so we can rewrite wikilinks across the vault
        let from_prefix = format!("{from_folder}/");
        let moved_pairs: Vec<(String, String)> = {
            let g = self.indexes.read().unwrap();
            g.get(&vault.id)
                .map(|idx| {
                    idx.notes
                        .keys()
                        .filter(|p| p.starts_with(&from_prefix))
                        .map(|old_p| {
                            let new_p = format!("{to_folder}/{}", &old_p[from_prefix.len()..]);
                            (old_p.clone(), new_p)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        if let Some(parent) = to_full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if same_entry {
            // Case-insensitive FS (Windows / macOS): rename through a temporary sibling with rollback on failure
            let tmp_name = format!(
                ".ren-dir-{}",
                &uuid::Uuid::new_v4().to_string()[..8]
            );
            let tmp_full = from_full.parent().unwrap_or(root).join(tmp_name);
            std::fs::rename(&from_full, &tmp_full)?;
            if let Err(err) = std::fs::rename(&tmp_full, &to_full) {
                let _ = std::fs::rename(&tmp_full, &from_full);
                return Err(err.into());
            }
        } else {
            std::fs::rename(&from_full, &to_full)?;
        }

        self.store.rename_folder_links(&vault.id, &from_folder, &to_folder)?;

        let mut updated_links = 0usize;
        let mut rewritten_paths: Vec<String> = Vec::new();
        if update_links && !moved_pairs.is_empty() {
            let moved_map: HashMap<&str, &str> = moved_pairs
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            let all_paths: Vec<String> = {
                let g = self.indexes.read().unwrap();
                g.get(&vault.id)
                    .map(|idx| idx.notes.keys().cloned().collect())
                    .unwrap_or_default()
            };
            for orig_path in all_paths {
                let cur_rel = moved_map
                    .get(orig_path.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| orig_path.clone());
                if notebook::is_notebook_path(&cur_rel) || html::is_html_path(&cur_rel) {
                    continue;
                }
                if canvas::is_canvas_path(&cur_rel) {
                    if let Ok(full_p) = resolve_in_vault(root, &cur_rel, false) {
                        if let Ok(raw) = std::fs::read_to_string(&full_p) {
                            if let Some(rewritten) = canvas::rewrite_canvas_links_for_move(
                                &raw,
                                &cur_rel,
                                &from_folder,
                                &to_folder,
                                &moved_pairs,
                            ) {
                                if atomic_write(&full_p, rewritten.as_bytes()).is_ok() {
                                    updated_links += 1;
                                    rewritten_paths.push(cur_rel);
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Ok(full_p) = resolve_in_vault(root, &cur_rel, false) {
                    if let Ok(mut raw) = std::fs::read_to_string(&full_p) {
                        let mut changed = false;
                        for (old_p, new_p) in &moved_pairs {
                            if let Some(rewritten) =
                                rewrite_all_links_for_move(&raw, &orig_path, &cur_rel, old_p, new_p)
                            {
                                raw = rewritten;
                                changed = true;
                            }
                        }
                        if changed && atomic_write(&full_p, raw.as_bytes()).is_ok() {
                            updated_links += 1;
                            rewritten_paths.push(cur_rel);
                        }
                    }
                }
            }
        }

        let mut force_refs: Vec<&str> = rewritten_paths.iter().map(String::as_str).collect();
        for (_, new_p) in &moved_pairs {
            force_refs.push(new_p.as_str());
        }
        self.refresh_vault_paths(&vault, &force_refs)?;
        self.emit_changed("folder", Some(&vault.id), Some(&to_folder));
        Ok(json!({
            "fromFolder": from_folder,
            "toFolder": to_folder,
            "movedNotes": moved_pairs.len(),
            "updatedLinks": updated_links,
        }))
    }

    fn cmd_folder_delete(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let raw_path = args["path"]
            .as_str()
            .or_else(|| args["folder"].as_str())
            .unwrap_or("");
        let folder = normalize_folder(raw_path)?;
        let permanent = args["permanent"].as_bool().unwrap_or(false);
        if folder.is_empty() || folder.split('/').any(|s| s.starts_with('.')) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                "Invalid folder path",
            ));
        }
        let root = Path::new(&vault.root_path);
        let full = resolve_in_vault(root, &folder, false)?;
        if !full.is_dir() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.folderNotFound",
                format!("Folder not found: {folder}"),
            ));
        }
        let prefix = format!("{folder}/");
        let affected_notes: usize = {
            let g = self.indexes.read().unwrap();
            g.get(&vault.id)
                .map(|idx| idx.notes.keys().filter(|p| p.starts_with(&prefix)).count())
                .unwrap_or(0)
        };

        if permanent {
            std::fs::remove_dir_all(&full)?;
            let _ = self.store.delete_folder_metadata(&vault.id, &folder);
        } else {
            let mut trash_rel = format!(".trash/{folder}");
            let mut trash_full = resolve_in_vault(root, &trash_rel, true)?;
            if trash_full.exists() {
                let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
                let short = &uuid::Uuid::new_v4().to_string()[..4];
                trash_rel = format!(".trash/{folder}-{stamp}-{short}");
                trash_full = resolve_in_vault(root, &trash_rel, true)?;
            }
            if let Some(p) = trash_full.parent() {
                std::fs::create_dir_all(p)?;
            }
            std::fs::rename(&full, &trash_full)?;
            let _ = self.store.rename_folder_links(&vault.id, &folder, &trash_rel);
        }

        self.refresh_vault(&vault)?;
        self.emit_changed("folder", Some(&vault.id), Some(&folder));
        Ok(json!({
            "deleted": true,
            "folder": folder,
            "movedToTrash": !permanent,
            "affectedNotes": affected_notes,
        }))
    }

    fn cmd_duplicate(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let src_path = ensure_note_path(&req_str(args, "path")?)?;
        let (raw, _) = self.get_raw_file_with_etag(&vault, &src_path)?;
        let (folder, file_name) = match src_path.rsplit_once('/') {
            Some((f, n)) => (f, n),
            None => ("", src_path.as_str()),
        };
        let stem = strip_note_ext(file_name);
        let copy_title = format!("{stem} Copy");
        self.create_locked(
            &vault,
            &json!({
                "vaultId": vault.id,
                "folder": folder,
                "title": copy_title,
                "raw": raw,
                "docKind": doc_kind_for_path(&src_path),
            }),
            "user",
        )
    }

    fn cmd_graph(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let focus = args["path"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(ensure_note_path)
            .transpose()?;
        let depth = args["depth"].as_u64().unwrap_or(1) as usize;
        let compact = args["compact"].as_bool().unwrap_or(false);
        let direction = match args["direction"].as_str().unwrap_or("both") {
            "in" | "incoming" => GraphDirection::Incoming,
            "out" | "outgoing" => GraphDirection::Outgoing,
            _ => GraphDirection::Both,
        };
        let include_orphans = args["includeOrphans"].as_bool().unwrap_or(true);
        let include_unresolved = args["includeUnresolved"].as_bool().unwrap_or(false);
        let include_attachments = args["includeAttachments"].as_bool().unwrap_or(false);
        let include_sessions = args["includeSessions"].as_bool().unwrap_or(false);
        let default_limit = if focus.is_some() {
            160
        } else if compact {
            5000
        } else {
            160
        };
        let max_nodes = args["limit"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(default_limit)
            .clamp(1, 5000);

        let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
        let empty = VaultIndex::default();
        let idx = idx_arc.as_deref().unwrap_or(&empty);

        let mut sessions_by_path: HashMap<String, Vec<NoteSessionLink>> = HashMap::new();
        if include_sessions {
            for l in self.store.links_for_vault(&vault.id).unwrap_or_default() {
                sessions_by_path
                    .entry(l.rel_path.clone())
                    .or_default()
                    .push(l);
            }
        }

        let mut allowed_paths: Option<HashSet<String>> = None;
        if let Some(q) = args["query"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let sopts = query::SearchOptions {
                case_sensitive: false,
                regex_mode: false,
                limit: 5000,
            };
            match query::parse_query(q, &sopts) {
                Ok(Some(expr)) => {
                    let res = query::execute_vault_search(
                        &vault,
                        idx,
                        &self.search_db,
                        &sessions_by_path,
                        &expr,
                        &sopts,
                    );
                    allowed_paths = Some(res.hits.into_iter().map(|h| h.meta.path).collect());
                }
                Ok(None) => {}
                Err(_) => {
                    // Never flash all unfiltered vault nodes while the user is typing an invalid regex
                    allowed_paths = Some(HashSet::new());
                }
            }
        }

        let opts = GraphOptions {
            focus_path: focus,
            depth,
            direction,
            compact,
            max_nodes,
            include_orphans,
            include_unresolved,
            include_attachments,
            include_sessions,
            allowed_paths,
        };
        let graph = idx.graph_with_options(&opts, &sessions_by_path);
        Ok(serde_json::to_value(graph)?)
    }

    fn cmd_graph_get_prefs(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let key = format!("graph_prefs:{}", vault.id);
        let raw = self.store.get_kv(&key)?;
        let prefs: Value = raw
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(|v: &Value| v.is_object())
            .unwrap_or_else(|| json!({}));
        Ok(json!({ "prefs": prefs }))
    }

    fn cmd_graph_save_prefs(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let prefs = args.get("prefs").filter(|v| v.is_object()).ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidParams",
                "prefs must be a JSON object",
            )
        })?;
        let serialized = serde_json::to_string(prefs)?;
        if serialized.len() > 32 * 1024 {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidParams",
                "Graph preferences exceed 32 KiB limit",
            ));
        }
        let key = format!("graph_prefs:{}", vault.id);
        self.store.set_kv(&key, &serialized)?;
        Ok(json!({ "ok": true }))
    }

    pub(crate) fn cmd_save(&self, args: &Value, actor: &str) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        self.save_locked(&vault, args, actor)
    }

    fn save_locked(&self, vault: &VaultConfig, args: &Value, actor: &str) -> Result<Value> {
        let path = ensure_note_path(&req_str(args, "path")?)?;
        let is_nb = notebook::is_notebook_path(&path);
        let is_canvas = canvas::is_canvas_path(&path);
        let max_bytes = max_bytes_for_note_path(&path);
        let full = resolve_in_vault(Path::new(&vault.root_path), &path, false)?;
        let disk_md = std::fs::metadata(&full).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {path}"),
            )
        })?;
        if !disk_md.is_file() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {path}"),
            ));
        }
        if disk_md.len() as usize > max_bytes {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                if is_nb { "notes.notebookTooLarge" } else { "notes.tooLarge" },
                if is_nb {
                    "Notebook exceeds 20 MiB size limit"
                } else {
                    "Note exceeds 2 MiB size limit"
                },
            ));
        }
        let disk_bytes = std::fs::read(&full)?;
        let disk_raw = String::from_utf8_lossy(&disk_bytes).to_string();
        let disk_etag = make_etag(crate::vault::meta_mtime_ms(&disk_md), &disk_bytes);

        if let Some(expected) = args["expectedEtag"].as_str().filter(|s| !s.is_empty()) {
            if expected != disk_etag {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "notes.conflict",
                    "Note was modified externally on disk",
                )
                .param("diskEtag", disk_etag)
                .into());
            }
        }

        let next_raw = if is_nb {
            let mut nb_next = if let Some(raw_in) = args["raw"].as_str() {
                if raw_in.len() > notebook::MAX_NOTEBOOK_BYTES {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.notebookTooLarge",
                        "Notebook exceeds 20 MiB size limit",
                    ));
                }
                notebook::rehydrate_outputs_from_disk(raw_in, Some(&disk_raw))?
            } else if let Some(body_in) = args["body"].as_str() {
                if body_in.len() > notebook::MAX_NOTEBOOK_BYTES {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.notebookTooLarge",
                        "Notebook exceeds 20 MiB size limit",
                    ));
                }
                notebook::rehydrate_outputs_from_disk(body_in, Some(&disk_raw))?
            } else if args["properties"].is_object() {
                notebook::validate_notebook_json(&disk_raw)?;
                disk_raw.clone()
            } else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.nothingToSave",
                    "Expected raw, body, or properties to save",
                ));
            };
            if let Some(props) = args["properties"].as_object() {
                let full_replace = args["replaceProperties"].as_bool().unwrap_or(false);
                nb_next = notebook::apply_notebook_properties(&nb_next, props, full_replace)?;
            }
            notebook::validate_notebook_json(&nb_next)?;
            if nb_next.len() > notebook::MAX_NOTEBOOK_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.notebookTooLarge",
                    "Notebook exceeds 20 MiB size limit",
                ));
            }
            nb_next
        } else if html::is_html_path(&path) {
            let html_next = args["html"]
                .as_str()
                .or_else(|| args["raw"].as_str())
                .or_else(|| args["body"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.nothingToSave",
                        "Expected raw, html, or body to save",
                    )
                })?;
            if html_next.len() > html::MAX_HTML_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.tooLarge",
                    "HTML artifact exceeds 2 MiB size limit",
                ));
            }
            html_next
        } else if is_canvas {
            let canvas_in = args["raw"]
                .as_str()
                .or_else(|| args["body"].as_str())
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.nothingToSave",
                        "Expected raw canvas JSON to save",
                    )
                })?;
            let normalized = canvas::validate_and_normalize_canvas(canvas_in)?;
            let cycle = {
                let g = self.indexes.read().unwrap();
                g.get(&vault.id)
                    .and_then(|idx| canvas::detect_canvas_cycle(idx, &path, &normalized))
            };
            if let Some(chain) = cycle {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.canvasCycle",
                    format!("Canvas file card cycle detected: {}", chain.join(" -> ")),
                ));
            }
            normalized
        } else {
            if let Some(props) = args["properties"].as_object() {
                if let Err(msg) = validate_property_keys(props) {
                    bail!(AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidPropertyKey", msg));
                }
            }
            let md_next = if let Some(raw_in) = args["raw"].as_str() {
                let mut s = raw_in.to_string();
                if let Some(props) = args["properties"].as_object() {
                    let full_replace = args["replaceProperties"].as_bool().unwrap_or(false);
                    s = apply_properties(&s, props, full_replace);
                }
                s
            } else if let Some(body_in) = args["body"].as_str() {
                let (yaml, _, _, eol) = split_frontmatter(&disk_raw);
                let mut combined = match yaml {
                    Some(y) => format!("---{eol}{y}---{eol}{body_in}"),
                    None => body_in.to_string(),
                };
                if let Some(props) = args["properties"].as_object() {
                    let full_replace = args["replaceProperties"].as_bool().unwrap_or(false);
                    combined = apply_properties(&combined, props, full_replace);
                }
                combined
            } else if let Some(props) = args["properties"].as_object() {
                let full_replace = args["replaceProperties"].as_bool().unwrap_or(false);
                apply_properties(&disk_raw, props, full_replace)
            } else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.nothingToSave",
                    "Expected raw, body, or properties to save",
                ));
            };
            if md_next.len() > MAX_NOTE_BYTES {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.tooLarge",
                    "Note exceeds 2 MiB size limit",
                ));
            }
            md_next
        };

        atomic_write(&full, next_raw.as_bytes())?;
        let mut undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        if disk_raw != next_raw {
            let coalesce_ms = if actor == "user" { 15_000 } else { 0 };
            let hist_before = if is_nb {
                notebook::strip_outputs_for_history(&disk_raw)
            } else {
                disk_raw
            };
            let hist_after = if is_nb {
                notebook::strip_outputs_for_history(&next_raw)
            } else {
                next_raw
            };
            if let Ok(effective_id) = self.store.push_history_coalesced(
                &HistoryEntry {
                    undo_id: undo_id.clone(),
                    vault_id: vault.id.clone(),
                    kind: "overwrite".into(),
                    rel_path: path.clone(),
                    from_path: None,
                    before_raw: Some(hist_before),
                    after_raw: Some(hist_after),
                    asset_rel_path: None,
                    before_asset_base64: None,
                    after_asset_base64: None,
                    actor: actor.to_string(),
                    created_at: now_ms(),
                },
                coalesce_ms,
            ) {
                undo_id = effective_id;
            }
            if is_nb {
                self.trim_notebook_history(&vault.id, &path);
            }
        }

        let sessions = self.store.links_for_note(&vault.id, &path)?;
        let detail = self.get_detail_after_refresh(vault, &path, sessions)?;
        self.emit_changed("note", Some(&vault.id), Some(&path));
        Ok(json!({ "note": detail, "undoId": undo_id }))
    }

    pub(crate) fn cmd_daily(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let date_str = args["date"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
        let folder = normalize_folder(&vault.daily_folder).unwrap_or_else(|_| "Daily".into());
        let stem = sanitize_filename(&date_str);
        let rel = if folder.is_empty() {
            format!("{stem}.md")
        } else {
            format!("{folder}/{stem}.md")
        };
        let full = resolve_in_vault(Path::new(&vault.root_path), &rel, false)?;
        if full.is_file() {
            let sessions = self.store.links_for_note(&vault.id, &rel)?;
            let detail = self.get_detail_after_refresh(&vault, &rel, sessions)?;
            return Ok(json!({ "note": detail, "created": false }));
        }
        let body = "## Today\n\n- [ ] \n\n## Notes\n\n".to_string();
        let mut props = Map::new();
        props.insert("tags".into(), json!(["daily"]));
        self.create_locked(
            &vault,
            &json!({
                "vaultId": vault.id,
                "folder": folder,
                "title": stem,
                "body": body,
                "properties": props,
                "openIfExists": true,
            }),
            "user",
        )
    }

    fn cmd_rename(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let from_path = ensure_note_path(&req_str(args, "fromPath")?)?;
        let from_kind = doc_kind_for_path(&from_path);
        let mut to_path = normalize_rel_path(&req_str(args, "toPath")?)?;
        let to_low = to_path.to_ascii_lowercase();
        match from_kind {
            "notebook" => {
                if to_low.ends_with(".md")
                    || to_low.ends_with(".html")
                    || to_low.ends_with(".htm")
                    || to_low.ends_with(".canvas")
                {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.invalidPath",
                        "Cannot change a .ipynb notebook extension via rename",
                    ));
                }
                if !to_low.ends_with(".ipynb") {
                    to_path.push_str(".ipynb");
                }
            }
            "html" => {
                if to_low.ends_with(".md") || to_low.ends_with(".ipynb") || to_low.ends_with(".canvas") {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.invalidPath",
                        "Cannot change a .html artifact extension via rename",
                    ));
                }
                if !(to_low.ends_with(".html") || to_low.ends_with(".htm")) {
                    to_path.push_str(".html");
                }
            }
            "canvas" => {
                if to_low.ends_with(".md")
                    || to_low.ends_with(".ipynb")
                    || to_low.ends_with(".html")
                    || to_low.ends_with(".htm")
                {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.invalidPath",
                        "Cannot change a .canvas extension via rename",
                    ));
                }
                if !to_low.ends_with(".canvas") {
                    to_path.push_str(".canvas");
                }
            }
            _ => {
                if to_low.ends_with(".ipynb")
                    || to_low.ends_with(".html")
                    || to_low.ends_with(".htm")
                    || to_low.ends_with(".canvas")
                {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.invalidPath",
                        "Cannot change a .md note extension via rename",
                    ));
                }
                if !to_low.ends_with(".md") {
                    to_path.push_str(".md");
                }
            }
        }
        let to_path = ensure_note_path(&to_path)?;
        let update_links = args["updateLinks"].as_bool().unwrap_or(true);
        let explicit_title = args["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let from_name = from_path.rsplit('/').next().unwrap_or(&from_path);
        let to_name = to_path.rsplit('/').next().unwrap_or(&to_path);
        let from_stem = strip_note_ext(from_name);
        let to_stem = strip_note_ext(to_name);
        let sync_title = explicit_title.or_else(|| (from_stem != to_stem).then_some(to_stem));

        let root = Path::new(&vault.root_path);
        let from_full = resolve_in_vault(root, &from_path, false)?;
        let to_full = resolve_in_vault(root, &to_path, false)?;
        if !from_full.is_file() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {from_path}"),
            ));
        }

        if from_path == to_path {
            let mut content_updated = false;
            if let Some(target_title) = sync_title {
                content_updated =
                    sync_embedded_title_on_disk(&to_full, from_kind, target_title, to_stem)?;
            }
            let sessions = self.store.links_for_note(&vault.id, &from_path)?;
            let detail = if content_updated {
                self.refresh_vault_paths(&vault, &[from_path.as_str()])?;
                let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
                let empty = VaultIndex::default();
                let idx = idx_arc.as_deref().unwrap_or(&empty);
                let det = idx.detail(&vault, &from_path, sessions)?;
                self.emit_changed("note", Some(&vault.id), Some(&from_path));
                det
            } else {
                self.get_detail_after_refresh(&vault, &from_path, sessions)?
            };
            return Ok(json!({ "note": detail, "updatedLinks": 0 }));
        }
        let case_only = from_path.eq_ignore_ascii_case(&to_path);
        let to_exists = std::fs::symlink_metadata(&to_full).is_ok();
        let same_underlying_file = if case_only && to_exists {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                match (std::fs::symlink_metadata(&from_full), std::fs::symlink_metadata(&to_full)) {
                    (Ok(a), Ok(b)) => {
                        !a.file_type().is_symlink()
                            && !b.file_type().is_symlink()
                            && a.dev() == b.dev()
                            && a.ino() == b.ino()
                    }
                    _ => false,
                }
            }
            #[cfg(not(unix))]
            {
                is_same_fs_entry(&from_full, &to_full)
            }
        } else {
            false
        };
        if to_exists && !same_underlying_file {
            bail!(AppError::coded(
                error_codes::ALREADY_EXISTS,
                "notes.alreadyExists",
                format!("A note already exists at: {to_path}"),
            ));
        }
        if let Some(p) = to_full.parent() {
            std::fs::create_dir_all(p)?;
        }
        if same_underlying_file {
            let ext_tag = ext_for_path(&from_path);
            let tmp = from_full.with_extension(format!("{ext_tag}.ren-{}", &uuid::Uuid::new_v4().to_string()[..6]));
            std::fs::rename(&from_full, &tmp)?;
            // If `to_full` still exists after moving `from_full` away, `from_full` and `to_full` were two distinct
            // hardlinks on a case-sensitive filesystem rather than aliases of the same directory entry: roll back.
            if std::fs::symlink_metadata(&to_full).is_ok() {
                let _ = std::fs::rename(&tmp, &from_full);
                bail!(AppError::coded(
                    error_codes::ALREADY_EXISTS,
                    "notes.alreadyExists",
                    format!("A note already exists at: {to_path}"),
                ));
            }
            if let Err(e) = std::fs::rename(&tmp, &to_full) {
                let _ = std::fs::rename(&tmp, &from_full);
                return Err(e.into());
            }
        } else {
            std::fs::rename(&from_full, &to_full)?;
        }
        self.store.rename_note_links(&vault.id, &from_path, &to_path)?;

        if let Some(target_title) = sync_title {
            let _ = sync_embedded_title_on_disk(&to_full, from_kind, target_title, to_stem);
        }

        let mut updated_links = 0usize;
        let mut rewritten_paths: Vec<String> = Vec::new();
        if update_links {
            let all_paths: Vec<String> = {
                let g = self.indexes.read().unwrap();
                g.get(&vault.id)
                    .map(|idx| idx.notes.keys().cloned().collect())
                    .unwrap_or_default()
            };
            for p in all_paths {
                let cur_rel = if p == from_path { to_path.clone() } else { p };
                if notebook::is_notebook_path(&cur_rel) || html::is_html_path(&cur_rel) {
                    continue;
                }
                if canvas::is_canvas_path(&cur_rel) {
                    if let Ok(full_p) = resolve_in_vault(root, &cur_rel, false) {
                        if let Ok(raw) = std::fs::read_to_string(&full_p) {
                            if let Some(rewritten) =
                                canvas::rewrite_canvas_links(&raw, &cur_rel, &from_path, &to_path)
                            {
                                if atomic_write(&full_p, rewritten.as_bytes()).is_ok() {
                                    updated_links += 1;
                                    rewritten_paths.push(cur_rel);
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Ok(full_p) = resolve_in_vault(root, &cur_rel, false) {
                    if let Ok(raw) = std::fs::read_to_string(&full_p) {
                        if let Some(rewritten) = rewrite_all_links(&raw, &cur_rel, &from_path, &to_path) {
                            if atomic_write(&full_p, rewritten.as_bytes()).is_ok() {
                                updated_links += 1;
                                rewritten_paths.push(cur_rel);
                            }
                        }
                    }
                }
            }
        }

        let sessions = self.store.links_for_note(&vault.id, &to_path)?;
        let mut force_refs: Vec<&str> = rewritten_paths.iter().map(String::as_str).collect();
        force_refs.push(to_path.as_str());
        self.refresh_vault_paths(&vault, &force_refs)?;
        let detail = {
            let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
            let empty = VaultIndex::default();
            let idx = idx_arc.as_deref().unwrap_or(&empty);
            idx.detail(&vault, &to_path, sessions)?
        };
        self.emit_changed("note", Some(&vault.id), Some(&to_path));
        Ok(json!({ "note": detail, "updatedLinks": updated_links }))
    }

    pub(crate) fn cmd_delete(&self, args: &Value, actor: &str) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        self.delete_locked(&vault, args, actor)
    }

    fn delete_locked(&self, vault: &VaultConfig, args: &Value, actor: &str) -> Result<Value> {
        let path = ensure_note_path(&req_str(args, "path")?)?;
        let is_nb = notebook::is_notebook_path(&path);
        let max_bytes = max_bytes_for_note_path(&path);
        let permanent = args["permanent"].as_bool().unwrap_or(false);
        let root = Path::new(&vault.root_path);
        let in_trash = path.split('/').next().is_some_and(|s| s.eq_ignore_ascii_case(".trash"));
        let full = resolve_in_vault(root, &path, in_trash)?;
        let md = std::fs::metadata(&full).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {path}"),
            )
        })?;
        if !md.is_file() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {path}"),
            ));
        }
        let before_raw = if md.len() as usize <= max_bytes {
            std::fs::read_to_string(&full).ok().map(|s| {
                if is_nb {
                    notebook::strip_outputs_for_history(&s)
                } else {
                    s
                }
            })
        } else {
            None
        };
        let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        if permanent || in_trash {
            std::fs::remove_file(&full)?;
            let _ = self.store.delete_note_metadata(&vault.id, &path);
            self.refresh_vault(vault)?;
            self.emit_changed("note", Some(&vault.id), Some(&path));
            return Ok(json!({ "deleted": true, "permanent": true }));
        }
        let mut trash_rel = format!(".trash/{path}");
        let mut trash_full = resolve_in_vault(root, &trash_rel, true)?;
        if trash_full.exists() {
            let ext = ext_for_path(&path);
            let stem_rel = strip_note_ext(&path);
            let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
            let short = &uuid::Uuid::new_v4().to_string()[..4];
            trash_rel = format!(".trash/{stem_rel}-{stamp}-{short}.{ext}");
            trash_full = resolve_in_vault(root, &trash_rel, true)?;
        }
        if let Some(p) = trash_full.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::rename(&full, &trash_full)?;
        let _ = self.store.rename_note_links(&vault.id, &path, &trash_rel);
        let _ = self.store.push_history(&HistoryEntry {
            undo_id: undo_id.clone(),
            vault_id: vault.id.clone(),
            kind: "delete".into(),
            rel_path: path.clone(),
            from_path: Some(trash_rel.clone()),
            before_raw,
            after_raw: None,
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: actor.to_string(),
            created_at: now_ms(),
        });
        self.refresh_vault_paths(vault, &[trash_rel.as_str()])?;
        self.emit_changed("note", Some(&vault.id), Some(&path));
        Ok(json!({ "deleted": true, "undoId": undo_id }))
    }

    fn cmd_restore(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let trash_path = ensure_note_path(&req_str(args, "path")?)?;
        if !trash_path.split('/').next().is_some_and(|s| s.eq_ignore_ascii_case(".trash")) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.notInTrash",
                "Path is not in trash",
            ));
        }
        let root = Path::new(&vault.root_path);
        let src = resolve_in_vault(root, &trash_path, true)?;
        if !src.is_file() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Trashed note not found: {trash_path}"),
            ));
        }
        let mut dst_rel = trash_path.split_once('/').map(|(_, rest)| rest).unwrap_or(&trash_path).to_string();
        let mut dst = resolve_in_vault(root, &dst_rel, false)?;
        if dst.exists() {
            let ext = ext_for_path(&trash_path);
            let stem = strip_note_ext(&dst_rel);
            let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
            dst_rel = format!("{stem}-restored-{stamp}.{ext}");
            dst = resolve_in_vault(root, &dst_rel, false)?;
        }
        if canvas::is_canvas_path(&dst_rel) {
            if let Ok(raw_canvas) = std::fs::read_to_string(&src) {
                let cycle = {
                    let g = self.indexes.read().unwrap();
                    g.get(&vault.id)
                        .and_then(|idx| canvas::detect_canvas_cycle(idx, &dst_rel, &raw_canvas))
                };
                if let Some(chain) = cycle {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.canvasCycle",
                        format!("Cannot restore canvas: cyclic reference detected ({})", chain.join(" -> ")),
                    ));
                }
            }
        }
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::rename(&src, &dst)?;
        let _ = self.store.rename_note_links(&vault.id, &trash_path, &dst_rel);
        let _ = self.store.delete_trash_tombstones(&vault.id, &trash_path);
        let sessions = self.store.links_for_note(&vault.id, &dst_rel)?;
        let detail = self.get_detail_after_refresh(&vault, &dst_rel, sessions)?;
        self.emit_changed("note", Some(&vault.id), Some(&dst_rel));
        Ok(json!({ "note": detail }))
    }

    fn cmd_trash_empty(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let root = Path::new(&vault.root_path);
        let canon_root = std::fs::canonicalize(root).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.vaultUnavailable",
                format!("Vault directory is not accessible: {}", root.display()),
            )
        })?;
        let trash_dir = canon_root.join(".trash");
        let mut stats = TrashPurgeStats::default();
        let mut touched_disk = false;
        let mut purge_err: Option<anyhow::Error> = None;

        match std::fs::symlink_metadata(&trash_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(AppError::forbidden(
                        "notes.pathEscape",
                        "Trash folder cannot be a symbolic link",
                    ));
                }
                if !meta.is_dir() {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.invalidPath",
                        "Trash path is not a directory",
                    ));
                }
                let canon_trash = std::fs::canonicalize(&trash_dir)?;
                let same_trash_slot = canon_trash.parent() == Some(canon_root.as_path())
                    && canon_trash
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(".trash"));
                if !same_trash_slot {
                    bail!(AppError::forbidden(
                        "notes.pathEscape",
                        "Trash folder escapes vault root",
                    ));
                }
                match purge_trash_dir_contents(&canon_root, &canon_trash, &canon_trash, &mut stats) {
                    Ok(kept_any) => {
                        if !kept_any {
                            let _ = std::fs::remove_dir(&trash_dir);
                        }
                        touched_disk = true;
                    }
                    Err(err) => {
                        if stats.deleted_files > 0 {
                            touched_disk = true;
                        }
                        purge_err = Some(err);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let mut remaining_trash_paths: HashSet<String> = HashSet::new();
        if purge_err.is_none() || touched_disk || stats.deleted_files > 0 {
            if let Err(refresh_err) = self.refresh_vault(&vault) {
                if purge_err.is_none() {
                    return Err(refresh_err);
                }
            }
            if let Ok(canon_trash) = std::fs::canonicalize(&trash_dir) {
                let same_trash_slot = canon_trash.parent() == Some(canon_root.as_path())
                    && canon_trash
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case(".trash"));
                if same_trash_slot && canon_trash.is_dir() {
                    collect_trash_md_paths(&canon_trash, &canon_trash, &mut remaining_trash_paths);
                }
            }
            let active_paths: HashSet<String> = {
                let g = self.indexes.read().unwrap();
                if let Some(idx) = g.get(&vault.id) {
                    remaining_trash_paths.extend(idx.trash.keys().cloned());
                    idx.notes.keys().cloned().collect()
                } else {
                    HashSet::new()
                }
            };
            let _ = self.store.purge_trash_metadata(
                &vault.id,
                &stats.deleted_note_paths,
                &active_paths,
                &remaining_trash_paths,
            );
            if touched_disk || stats.deleted_files > 0 {
                self.emit_changed("note", Some(&vault.id), None);
            }
        }
        if let Some(err) = purge_err {
            return Err(err);
        }
        Ok(json!({
            "emptied": true,
            "deletedNotes": stats.deleted_notes,
            "deletedFiles": stats.deleted_files,
            "skippedSymlinks": stats.skipped_symlinks,
        }))
    }

    pub(crate) fn cmd_toggle_check(&self, args: &Value, actor: &str) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let path = ensure_markdown_path(&req_str(args, "path")?)?;
        let line = args["line"].as_u64().unwrap_or(0) as usize;
        let checked = args["checked"].as_bool().unwrap_or(true);
        let (raw, _) = self.get_raw_file_with_etag(&vault, &path)?;
        let Some(updated) = toggle_check_at_line(&raw, line, checked) else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.checkboxNotFound",
                format!("No checkbox found at line {line}"),
            ));
        };
        self.save_locked(
            &vault,
            &json!({
                "vaultId": vault.id,
                "path": path,
                "raw": updated,
                "expectedEtag": args["expectedEtag"],
            }),
            actor,
        )
    }

    pub(crate) fn cmd_search(&self, args: &Value) -> Result<Value> {
        let raw_query = args["query"].as_str().unwrap_or("").trim();
        let limit = args["limit"].as_u64().unwrap_or(50).min(200) as usize;
        let case_sensitive = args["caseSensitive"].as_bool().unwrap_or(false);
        let regex_mode = args["regex"].as_bool().unwrap_or(false);
        if raw_query.is_empty() {
            return Ok(json!({ "hits": [], "totalNotes": 0, "totalMatches": 0 }));
        }
        let opts = query::SearchOptions {
            case_sensitive,
            regex_mode,
            limit,
        };
        let parsed = match query::parse_query(raw_query, &opts) {
            Ok(Some(expr)) => expr,
            Ok(None) => return Ok(json!({ "hits": [], "totalNotes": 0, "totalMatches": 0 })),
            Err(e) => {
                // Return non-fatal structured query error so interactive search inputs can show bilingual hints
                let detail = e.downcast_ref::<AppError>().and_then(|ae| ae.detail.clone());
                let msg = e
                    .downcast_ref::<AppError>()
                    .map(|ae| ae.message.clone())
                    .unwrap_or_else(|| format!("{e:#}"));
                return Ok(json!({
                    "hits": [],
                    "totalNotes": 0,
                    "totalMatches": 0,
                    "error": msg,
                    "errorDetail": detail,
                }));
            }
        };
        let target_vaults: Vec<VaultConfig> =
            if let Some(vid) = args["vaultId"].as_str().filter(|s| !s.is_empty()) {
                vec![self.resolve_vault(Some(vid))?]
            } else {
                self.store.list_vaults()?
            };

        let mut all_hits = Vec::new();
        let mut total_notes = 0usize;
        let mut total_matches = 0usize;
        for v in target_vaults {
            let idx_arc = {
                let g = self.indexes.read().unwrap();
                g.get(&v.id).cloned()
            };
            if let Some(idx) = idx_arc {
                let links = self.store.links_for_vault(&v.id).unwrap_or_default();
                let mut by_path: HashMap<String, Vec<NoteSessionLink>> = HashMap::new();
                for l in links {
                    by_path.entry(l.rel_path.clone()).or_default().push(l);
                }
                let res = query::execute_vault_search(&v, &idx, &self.search_db, &by_path, &parsed, &opts);
                total_notes += res.total_notes;
                total_matches += res.total_matches;
                all_hits.extend(res.hits);
            }
        }
        all_hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then(b.meta.updated_at.cmp(&a.meta.updated_at))
                .then(a.meta.path.cmp(&b.meta.path))
        });
        all_hits.truncate(limit.max(1));
        Ok(json!({
            "hits": all_hits,
            "totalNotes": total_notes,
            "totalMatches": total_matches,
        }))
    }

    /// Store per-page extracted text for a PDF asset inside `notes-search.db` (deduplicated by `etag`).
    pub(crate) fn cmd_pdf_index_text(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel_path = req_str(args, "relPath")?;
        let note_path = args["notePath"].as_str();
        let (canonical_rel, _, _, _, preview_kind, live_etag) =
            resolve_existing_media_asset(&vault, note_path, &rel_path)?;
        if preview_kind != "pdf" {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.unsupportedMedia",
                "Target asset is not a PDF file",
            ));
        }
        let req_etag = args["etag"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(live_etag.as_str());
        if self
            .search_db
            .is_pdf_indexed(&vault.id, &canonical_rel, req_etag)?
        {
            return Ok(json!({ "ok": true, "relPath": canonical_rel, "indexedPages": 0, "cached": true }));
        }
        let mut pages: Vec<(usize, String)> = Vec::new();
        if let Some(arr) = args["pages"].as_array() {
            for item in arr.iter().take(2000) {
                let page_num = item["page"].as_u64().unwrap_or(0) as usize;
                let text = item["text"].as_str().unwrap_or("").to_string();
                if page_num > 0 && !text.trim().is_empty() {
                    pages.push((page_num, text));
                }
            }
        }
        let indexed = self
            .search_db
            .index_pdf_pages(&vault.id, &canonical_rel, req_etag, &pages)?;
        Ok(json!({
            "ok": true,
            "relPath": canonical_rel,
            "indexedPages": indexed,
            "cached": false,
        }))
    }

    /// Return headings, existing `^block-id` anchors, and unindexed block candidates for a note (used by `[[#` / `[[#^` completion).
    pub(crate) fn cmd_anchors(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let raw_path = req_str(args, "path")?;
        let resolved_path = {
            let g = self.indexes.read().unwrap();
            let idx = g.get(&vault.id);
            if let Some(idx) = idx {
                if idx.notes.contains_key(&raw_path) {
                    raw_path.clone()
                } else {
                    idx.resolve_wikilink(&raw_path).unwrap_or(raw_path.clone())
                }
            } else {
                raw_path.clone()
            }
        };
        let path = ensure_note_path(&resolved_path)?;
        if notebook::is_notebook_path(&path) || html::is_html_path(&path) || canvas::is_canvas_path(&path) {
            let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
            let headings = idx_arc
                .and_then(|idx| idx.notes.get(&path).map(|n| n.outline.clone()))
                .unwrap_or_default();
            return Ok(json!({
                "path": path,
                "headings": headings,
                "blocks": [],
                "candidates": [],
            }));
        }
        let (raw, etag) = self.get_raw_file_with_etag(&vault, &path)?;
        let doc = parse_doc(&raw);
        let headings = parse_outline(&doc.body, doc.frontmatter_lines);
        let blocks = parse_blocks(&doc.body, doc.frontmatter_lines);
        let candidates = extract_anchor_candidates(&doc.body, doc.frontmatter_lines, &blocks);
        Ok(json!({
            "path": path,
            "etag": etag,
            "headings": headings,
            "blocks": blocks,
            "candidates": candidates,
        }))
    }

    /// Vault-wide search over indexed `^block-id` blocks (for `[[^^` global block completion).
    pub(crate) fn cmd_search_blocks(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let query = args["query"].as_str().unwrap_or("");
        let limit = args["limit"].as_u64().unwrap_or(20).min(80) as usize;
        let hits = {
            let g = self.indexes.read().unwrap();
            g.get(&vault.id)
                .map(|idx| idx.search_blocks(query, limit))
                .unwrap_or_default()
        };
        Ok(json!({ "hits": hits }))
    }

    /// Ensure a target body line ends with an Obsidian `^block-id` (auto-stamping a 6-char hex ID with undo snapshot).
    pub(crate) fn cmd_ensure_block_id(&self, args: &Value, actor: &str) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let path = ensure_markdown_path(&req_str(args, "path")?)?;
        let line = args["line"].as_u64().unwrap_or(0) as usize;
        if line == 0 {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidParams",
                "Line number must be >= 1",
            ));
        }
        let (disk_raw, disk_etag) = self.get_raw_file_with_etag(&vault, &path)?;
        if let Some(expected) = args["expectedEtag"].as_str().filter(|s| !s.is_empty()) {
            if expected != disk_etag {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "notes.conflict",
                    "Note was modified externally on disk",
                )
                .param("diskEtag", disk_etag)
                .into());
            }
        }
        let Some((updated_raw, block_id)) = append_block_id_to_line(&disk_raw, line) else {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidParams",
                format!("Cannot attach a block ID to line {line}"),
            ));
        };
        if updated_raw == disk_raw {
            return Ok(json!({
                "path": path,
                "blockId": block_id,
                "line": line,
                "etag": disk_etag,
                "changed": false,
            }));
        }
        let full = resolve_in_vault(Path::new(&vault.root_path), &path, false)?;
        atomic_write(&full, updated_raw.as_bytes())?;
        let undo_id = uuid::Uuid::new_v4().to_string();
        let _ = self.store.push_history(&HistoryEntry {
            undo_id: undo_id.clone(),
            vault_id: vault.id.clone(),
            kind: "overwrite".into(),
            rel_path: path.clone(),
            from_path: None,
            before_raw: Some(disk_raw),
            after_raw: Some(updated_raw),
            asset_rel_path: None,
            before_asset_base64: None,
            after_asset_base64: None,
            actor: actor.to_string(),
            created_at: now_ms(),
        });
        self.refresh_vault_paths(&vault, &[path.as_str()])?;
        let (_, new_etag) = self.get_raw_file_with_etag(&vault, &path)?;
        self.emit_changed("note", Some(&vault.id), Some(&path));
        Ok(json!({
            "path": path,
            "blockId": block_id,
            "line": line,
            "etag": new_etag,
            "undoId": undo_id,
            "changed": true,
        }))
    }

    /// Lazy-loaded backlinks, incoming unlinked mentions (with alias matching), and Aho-Corasick outgoing unlinked mentions.
    pub(crate) fn cmd_mentions(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let path = ensure_note_path(&req_str(args, "path")?)?;
        let is_md = !notebook::is_notebook_path(&path) && !html::is_html_path(&path) && !canvas::is_canvas_path(&path);
        let disk_body = if is_md {
            self.get_raw_file_with_etag(&vault, &path).ok().map(|(raw, _)| {
                let doc = parse_doc(&raw);
                (doc.body, doc.frontmatter_lines)
            })
        } else {
            None
        };
        let g = self.indexes.read().unwrap();
        let empty = VaultIndex::default();
        let idx = g.get(&vault.id).map(|v| v.as_ref()).unwrap_or(&empty);
        let backlinks = idx.get_backlinks(&path);
        let title = idx
            .notes
            .get(&path)
            .map(|n| n.meta.title.clone())
            .unwrap_or_else(|| strip_note_ext(path.rsplit('/').next().unwrap_or(&path)).to_string());
        let unlinked_mentions = idx.unlinked_mentions(&path, &title);
        let outgoing_unlinked_mentions = match disk_body {
            Some((body, fm_lines)) => idx.outgoing_unlinked_mentions(&path, &body, fm_lines),
            None => Vec::new(),
        };
        Ok(json!({
            "path": path,
            "backlinks": backlinks,
            "unlinkedMentions": unlinked_mentions,
            "outgoingUnlinkedMentions": outgoing_unlinked_mentions,
        }))
    }

    fn cmd_notebook_output(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let path = ensure_note_path(&req_str(args, "path")?)?;
        if !notebook::is_notebook_path(&path) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                format!("Path is not a .ipynb notebook: {path}"),
            ));
        }
        let ref_id = req_str(args, "refId")?;
        let (disk_raw, disk_etag) = self.get_raw_file_with_etag(&vault, &path)?;
        if let Some(expected_etag) = args["expectedEtag"].as_str().filter(|s| !s.is_empty()) {
            if expected_etag != disk_etag {
                return Err(AppError::coded(
                    error_codes::CONFLICT,
                    "notes.conflict",
                    "Notebook was modified externally on disk",
                )
                .param("diskEtag", disk_etag)
                .into());
            }
        }
        let expected_sha = args["sha256"]
            .as_str()
            .or_else(|| args["expectedSha256"].as_str())
            .filter(|s| !s.trim().is_empty());
        let extracted = notebook::extract_detached_output(&disk_raw, &ref_id, expected_sha)?;
        Ok(serde_json::to_value(extracted)?)
    }

    fn cmd_notebook_export_markdown(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let path = ensure_note_path(&req_str(args, "path")?)?;
        if !notebook::is_notebook_path(&path) {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidPath",
                format!("Path is not a .ipynb notebook: {path}"),
            ));
        }
        let (disk_raw, _) = self.get_raw_file_with_etag(&vault, &path)?;
        let title_override = args["title"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let (md_raw, resolved_title, assets) =
            notebook::export_notebook_to_markdown(&vault, &disk_raw, &path, title_override)?;
        let default_folder = path.rsplit_once('/').map(|(f, _)| f).unwrap_or("");
        let folder = match args["folder"].as_str() {
            Some(f) => normalize_folder(f)?,
            None => default_folder.to_string(),
        };
        let mut created = self.create_locked(
            &vault,
            &json!({
                "vaultId": vault.id,
                "folder": folder,
                "title": resolved_title,
                "raw": md_raw,
                "docKind": "markdown",
            }),
            "user",
        )?;
        if let Some(obj) = created.as_object_mut() {
            obj.insert("assets".into(), json!(assets));
        }
        Ok(created)
    }

    fn cmd_upload_asset(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let filename = args["filename"].as_str().unwrap_or("image.png");
        let note_path = args["notePath"].as_str();
        let overwrite_path = args["overwritePath"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let b64 = req_str(args, "dataBase64")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidBase64", format!("Invalid base64: {e}")))?;
        let (rel_path, mime_type, media_kind, overwritten) = if let Some(existing) = overwrite_path {
            let (rp, mt) = overwrite_image_asset(&vault, note_path, existing, &bytes)?;
            (rp, mt, "image", true)
        } else {
            let (rp, mt, kind) = save_media_asset(&vault, filename, &bytes)?;
            (rp, mt, kind, false)
        };
        let default_alt = if rel_path.to_ascii_lowercase().ends_with(".excalidraw.png") {
            "Whiteboard"
        } else {
            ""
        };
        let alt = args["alt"]
            .as_str()
            .unwrap_or(default_alt)
            .replace(['[', ']', '\r', '\n'], "");
        if overwritten {
            self.emit_changed("asset", Some(&vault.id), Some(&rel_path));
        }
        let markdown = if media_kind == "image" {
            format!("![{alt}]({rel_path})")
        } else {
            format!("![[{rel_path}]]")
        };
        Ok(json!({
            "relPath": rel_path,
            "mimeType": mime_type,
            "kind": media_kind,
            "markdown": markdown,
            "overwritten": overwritten,
        }))
    }

    fn cmd_read_asset(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel = req_str(args, "relPath")?;
        let note_path = args["notePath"].as_str();
        let (bytes, mime) = match read_image_asset(&vault, note_path, &rel) {
            Ok(res) => res,
            Err(_) if rel.trim().to_ascii_lowercase().ends_with(".svg") => {
                let (_, full, size_bytes, mime, kind, _) =
                    resolve_existing_media_asset(&vault, note_path, &rel)?;
                if kind != "image" || size_bytes > MAX_SVG_ASSET_BYTES {
                    bail!(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "notes.unsupportedImage",
                        "Unsupported SVG asset",
                    ));
                }
                (std::fs::read(&full)?, mime)
            }
            Err(e) => return Err(e),
        };
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(json!({
            "mimeType": mime,
            "dataBase64": data_b64,
            "dataUrl": format!("data:{mime};base64,{data_b64}"),
        }))
    }

    /// Resolve one or a batch of Obsidian `![[...]]` transclusions / media embeds with cycle detection.
    pub(crate) fn cmd_resolve_embed(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let source_path = args["sourcePath"].as_str().or_else(|| args["notePath"].as_str());
        let ancestors: Vec<String> = args["ancestors"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let max_bytes = args["maxBytes"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(embed::MAX_EMBED_BYTES);

        let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
        let empty = VaultIndex::default();
        let idx = idx_arc.as_deref().unwrap_or(&empty);

        if let Some(targets) = args["targets"].as_array() {
            let mut items = Vec::with_capacity(targets.len().min(64));
            for t in targets.iter().take(64) {
                let raw = t.as_str().unwrap_or("");
                items.push(embed::resolve_embed(
                    &vault,
                    idx,
                    source_path,
                    raw,
                    &ancestors,
                    max_bytes,
                ));
            }
            return Ok(json!({ "items": items }));
        }

        let target = req_str(args, "target")?;
        let item = embed::resolve_embed(&vault, idx, source_path, &target, &ancestors, max_bytes);
        Ok(serde_json::to_value(item)?)
    }

    /// Resolve a vault media asset (image / SVG / PDF / audio / video up to 50 MiB) and issue a local
    /// `preview.file` HTTP 206 streaming token via ClientHub (never leaking raw desktop paths).
    async fn cmd_asset_stream(self: &Arc<Self>, args: Value) -> Result<Value> {
        let me = self.clone();
        let want_http_stream = args["httpStream"].as_bool() == Some(true);
        let (canonical_rel, full_path, size_bytes, mime_type, kind, etag) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let vault = me.resolve_vault(args["vaultId"].as_str())?;
                let rel = req_str(&args, "relPath")?;
                let note_path = args["notePath"].as_str();
                resolve_existing_media_asset(&vault, note_path, &rel)
            })
            .await??;

        let preview_name = canonical_rel
            .rsplit('/')
            .next()
            .unwrap_or(&canonical_rel)
            .to_string();

        // Issue a single-file streaming preview token on the local host when available (HTTP 206 Range).
        // Remote callers ignore the desktop-local token and fall back to chunked `notes.assetChunk`.
        let preview_res = self
            .hub
            .call(
                "preview.file",
                json!({
                    "id": "local",
                    "path": full_path.to_string_lossy(),
                    "kind": kind,
                    "httpStream": want_http_stream && (kind == "video" || kind == "audio"),
                }),
            )
            .await
            .ok();

        let preview_token = preview_res
            .as_ref()
            .and_then(|v| v["token"].as_str())
            .map(str::to_string);
        let http_base = preview_res
            .as_ref()
            .and_then(|v| v["httpBase"].as_str())
            .map(str::to_string);

        Ok(json!({
            "relPath": canonical_rel,
            "mimeType": mime_type,
            "kind": kind,
            "sizeBytes": size_bytes,
            "etag": etag,
            "previewName": preview_name,
            "previewToken": preview_token,
            "httpBase": http_base,
        }))
    }

    /// Chunked binary asset read (`<= 1 MiB` per call) so remote relay clients (4 MiB WS limit) can stream
    /// large PDF, audio, and video assets without ever blowing up WebSocket message caps.
    fn cmd_asset_chunk(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel = req_str(args, "relPath")?;
        let note_path = args["notePath"].as_str();
        let offset = args["offset"].as_u64().unwrap_or(0);
        let length = args["length"]
            .as_u64()
            .map(|n| (n as usize).clamp(1, MAX_ASSET_CHUNK_BYTES))
            .unwrap_or(MAX_ASSET_CHUNK_BYTES);

        let (canonical_rel, full_path, _, mime_type, kind, etag) =
            resolve_existing_media_asset(&vault, note_path, &rel)?;
        let (bytes, total_size, eof) = read_asset_chunk(&full_path, offset, length)?;
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(json!({
            "relPath": canonical_rel,
            "mimeType": mime_type,
            "kind": kind,
            "offset": offset,
            "length": bytes.len(),
            "totalSize": total_size,
            "eof": eof,
            "etag": etag,
            "dataBase64": data_b64,
        }))
    }

    fn cmd_bookmarks_list(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let _ = self.store.import_obsidian_bookmarks_if_needed(
            &vault.id,
            Path::new(&vault.root_path),
            false,
        );
        let bookmarks = self.store.list_bookmarks(&vault.id)?;
        Ok(json!({ "vaultId": vault.id, "bookmarks": bookmarks }))
    }

    fn cmd_bookmarks_add(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let kind = req_str(args, "kind")?;
        if !matches!(kind.as_str(), "file" | "heading" | "block" | "search" | "folder" | "group") {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidParams",
                format!("Unsupported bookmark kind: {kind}"),
            ));
        }
        let parent_id = args["parentId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let path = match args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) if kind == "folder" => Some(normalize_folder(p)?),
            Some(p) => Some(normalize_rel_path(p)?),
            None => None,
        };
        let subpath = args["subpath"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let query = args["query"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let raw_title = args["title"].as_str().map(str::trim).unwrap_or("");
        let title = if !raw_title.is_empty() {
            raw_title.to_string()
        } else if let Some(ref p) = path {
            strip_note_ext(p.rsplit('/').next().unwrap_or(p)).to_string()
        } else if let Some(ref q) = query {
            q.clone()
        } else {
            "Bookmark".to_string()
        };
        let explicit_order = args["sortOrder"].as_i64();
        let bm = NoteBookmark {
            id: format!("bm-{}", &uuid::Uuid::new_v4().to_string()[..10]),
            vault_id: vault.id.clone(),
            parent_id,
            kind,
            title,
            path,
            subpath,
            query,
            sort_order: explicit_order.unwrap_or(0),
            created_at: now_ms(),
        };
        let saved = self.store.add_bookmark(&bm, explicit_order)?;
        self.emit_changed("bookmarks", Some(&vault.id), None);
        Ok(json!({ "bookmark": saved }))
    }

    fn cmd_bookmarks_update(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let id = req_str(args, "id")?;
        let title = args["title"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let parent_id = if args.get("parentId").is_some() {
            Some(args["parentId"].as_str().map(str::trim).filter(|s| !s.is_empty()))
        } else {
            None
        };
        let query = args["query"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let updated = self.store.update_bookmark(&vault.id, &id, title, parent_id, query)?;
        if updated {
            self.emit_changed("bookmarks", Some(&vault.id), None);
        }
        Ok(json!({ "updated": updated }))
    }

    fn cmd_bookmarks_reorder(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let ordered_ids: Vec<String> = args["orderedIds"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let parent_id = args["parentId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        self.store.reorder_bookmarks(&vault.id, &ordered_ids, parent_id)?;
        self.emit_changed("bookmarks", Some(&vault.id), None);
        Ok(json!({ "ok": true }))
    }

    fn cmd_bookmarks_remove(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let id = req_str(args, "id")?;
        let removed = self.store.remove_bookmark(&vault.id, &id)?;
        if removed {
            self.emit_changed("bookmarks", Some(&vault.id), None);
        }
        Ok(json!({ "removed": removed }))
    }

    fn cmd_bookmarks_reimport_obsidian(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let imported = self.store.import_obsidian_bookmarks_if_needed(
            &vault.id,
            Path::new(&vault.root_path),
            true,
        )?;
        let bookmarks = self.store.list_bookmarks(&vault.id)?;
        self.emit_changed("bookmarks", Some(&vault.id), None);
        Ok(json!({ "imported": imported, "bookmarks": bookmarks }))
    }

    fn cmd_board_render_result(&self, args: &Value) -> Result<Value> {
        let req_id = req_str(args, "reqId")?;
        let tx = self.board_renders.lock().unwrap().remove(&req_id);
        let Some(tx) = tx else {
            return Ok(json!({ "ok": false, "stale": true }));
        };
        let ok = args["ok"].as_bool().unwrap_or(false);
        if ok {
            let b64 = args["dataBase64"].as_str().unwrap_or("").to_string();
            let _ = tx.send(Ok(b64));
        } else {
            let err = args["error"]
                .as_str()
                .unwrap_or("Unknown board render error")
                .to_string();
            let _ = tx.send(Err(err));
        }
        Ok(json!({ "ok": true }))
    }

    fn cmd_board_lock(&self, args: &Value) -> Result<Value> {
        let lock_id = args["lockId"].as_str().unwrap_or("default").to_string();
        let locked = args["locked"].as_bool().unwrap_or(false);
        let now = Instant::now();
        if !locked {
            // Release by lockId across all keys so unlocking still succeeds even if the board file was deleted or moved
            let mut map = self.board_locks.lock().unwrap();
            map.retain(|_, locks| {
                locks.remove(&lock_id);
                locks.retain(|_, exp| *exp > now);
                !locks.is_empty()
            });
            return Ok(json!({ "ok": true, "locked": false }));
        }
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel_ref = req_str(args, "relPath")?;
        let note_path = args["notePath"].as_str();
        let canonical = resolve_existing_image_asset(&vault, note_path, &rel_ref)
            .map(|(c, _, _, _)| c)
            .unwrap_or_else(|_| rel_ref.trim().replace('\\', "/"));
        let key = (vault.id.clone(), canonical.to_lowercase());
        let mut map = self.board_locks.lock().unwrap();
        map.retain(|_, locks| {
            locks.retain(|_, exp| *exp > now);
            !locks.is_empty()
        });
        map.entry(key)
            .or_default()
            .insert(lock_id, now + BOARD_LOCK_TTL);
        Ok(json!({ "ok": true, "relPath": canonical, "locked": true }))
    }

    fn cmd_board_bridge_ready(&self, args: &Value) -> Result<Value> {
        let client_key = args["clientKey"].as_str().unwrap_or("desktop").to_string();
        let ready = args["ready"].as_bool().unwrap_or(true);
        let now = Instant::now();
        let mut map = self.board_bridge_clients.lock().unwrap();
        map.retain(|_, exp| *exp > now);
        if ready {
            map.insert(client_key, now + BOARD_BRIDGE_TTL);
        } else {
            map.remove(&client_key);
        }
        Ok(json!({ "ok": true, "bridges": map.len() }))
    }

    /// Atomically overwrite an existing `.excalidraw.png` on disk and push a binary undo snapshot.
    pub(crate) fn apply_board_patch_direct(
        &self,
        vault: &VaultConfig,
        canonical_rel: &str,
        note_path: Option<&str>,
        new_bytes: &[u8],
        expected_sha: Option<&str>,
        force: bool,
        actor: &str,
    ) -> Result<String> {
        validate_board_png_size(new_bytes)?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        if self.is_board_locked(&vault.id, canonical_rel) {
            bail!(AppError::coded(
                error_codes::CONFLICT,
                "notes.boardLocked",
                format!("Whiteboard '{canonical_rel}' is currently open in the Excalidraw editor; close it before applying AI edits."),
            ));
        }
        let (_, full, prev_bytes, _) = resolve_existing_image_asset(vault, note_path, canonical_rel)?;
        if !force {
            if let Some(exp) = expected_sha {
                let cur_sha = Self::bytes_sha256_hex(&prev_bytes);
                if cur_sha != exp {
                    bail!(AppError::coded(
                        error_codes::CONFLICT,
                        "notes.boardConflict",
                        "Whiteboard was modified on disk since the AI read it",
                    ));
                }
            }
        }
        atomic_write(&full, new_bytes)?;
        let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let before_b64 = base64::engine::general_purpose::STANDARD.encode(&prev_bytes);
        let after_b64 = base64::engine::general_purpose::STANDARD.encode(new_bytes);
        let _ = self.store.push_history(&HistoryEntry {
            undo_id: undo_id.clone(),
            vault_id: vault.id.clone(),
            kind: "board_overwrite".into(),
            rel_path: note_path.unwrap_or(canonical_rel).to_string(),
            from_path: None,
            before_raw: None,
            after_raw: None,
            asset_rel_path: Some(canonical_rel.to_string()),
            before_asset_base64: Some(before_b64),
            after_asset_base64: Some(after_b64),
            actor: actor.to_string(),
            created_at: now_ms(),
        });
        self.emit_changed("asset", Some(&vault.id), Some(canonical_rel));
        Ok(undo_id)
    }

    /// Atomically write a new `.excalidraw.png` asset and optionally update the host note Markdown,
    /// recording a single combined `board_create` undo snapshot.
    pub(crate) fn apply_board_create_direct(
        &self,
        vault: &VaultConfig,
        asset_rel: &str,
        new_bytes: &[u8],
        note_path: Option<&str>,
        proposed_note_raw: Option<&str>,
        expected_note_etag: Option<&str>,
        force: bool,
        actor: &str,
    ) -> Result<String> {
        validate_board_png_size(new_bytes)?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let root = Path::new(&vault.root_path);
        let asset_full = resolve_in_vault(root, asset_rel, false)?;

        let mut before_note: Option<String> = None;
        let mut after_note: Option<String> = None;
        let mut note_rel_clean: Option<String> = None;

        if let (Some(np), Some(next_raw)) = (note_path, proposed_note_raw) {
            let clean_np = ensure_markdown_path(np)?;
            let note_full = resolve_in_vault(root, &clean_np, false)?;
            let (disk_raw, disk_etag) = self.get_raw_file_with_etag(vault, &clean_np)?;
            if !force {
                if let Some(exp_etag) = expected_note_etag {
                    if disk_etag != exp_etag {
                        bail!(AppError::coded(
                            error_codes::CONFLICT,
                            "notes.conflict",
                            "Note was modified externally on disk",
                        ));
                    }
                }
            }
            atomic_write(&asset_full, new_bytes)?;
            atomic_write(&note_full, next_raw.as_bytes())?;
            before_note = Some(disk_raw);
            after_note = Some(next_raw.to_string());
            note_rel_clean = Some(clean_np);
        } else {
            atomic_write(&asset_full, new_bytes)?;
        }

        let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        let after_b64 = base64::engine::general_purpose::STANDARD.encode(new_bytes);
        let _ = self.store.push_history(&HistoryEntry {
            undo_id: undo_id.clone(),
            vault_id: vault.id.clone(),
            kind: "board_create".into(),
            rel_path: note_rel_clean.clone().unwrap_or_else(|| asset_rel.to_string()),
            from_path: None,
            before_raw: before_note,
            after_raw: after_note,
            asset_rel_path: Some(asset_rel.to_string()),
            before_asset_base64: None,
            after_asset_base64: Some(after_b64),
            actor: actor.to_string(),
            created_at: now_ms(),
        });

        self.emit_changed("asset", Some(&vault.id), Some(asset_rel));
        if let Some(ref np) = note_rel_clean {
            let _ = self.refresh_vault_paths(vault, &[np.as_str()]);
            self.emit_changed("note", Some(&vault.id), Some(np));
        }
        Ok(undo_id)
    }

    fn cmd_links_list(&self, args: &Value) -> Result<Value> {
        if let (Some(host_id), Some(session_id)) = (args["hostId"].as_str(), args["sessionId"].as_str()) {
            let links = self.store.links_for_session(host_id, session_id)?;
            // Enrich with note metadata when available
            let g = self.indexes.read().unwrap();
            let enriched: Vec<Value> = links
                .into_iter()
                .map(|l| {
                    let meta = g
                        .get(&l.vault_id)
                        .and_then(|idx| idx.notes.get(&l.rel_path))
                        .map(|n| n.meta.clone());
                    json!({ "link": l, "note": meta })
                })
                .collect();
            return Ok(json!({ "items": enriched }));
        }
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let links = if let Some(path) = args["path"].as_str().filter(|s| !s.is_empty()) {
            let clean = normalize_rel_path(path)?;
            self.store.links_for_note(&vault.id, &clean)?
        } else {
            self.store.links_for_vault(&vault.id)?
        };
        Ok(json!({ "links": links }))
    }

    pub(crate) fn link_session_internal(
        &self,
        vault_id: &str,
        rel_path: &str,
        host_id: &str,
        session_id: &str,
        role: &str,
        title_override: Option<&str>,
        agent_override: Option<&str>,
    ) -> Result<NoteSessionLink> {
        let obs = self
            .sessions
            .lock()
            .unwrap()
            .get(&(host_id.to_string(), session_id.to_string()))
            .cloned();
        let title_snapshot = title_override
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| obs.as_ref().map(|o| o.title.clone()))
            .unwrap_or_default();
        let parsed_arg_agent = agent_override.unwrap_or("");
        let tool_snapshot = match (parsed_arg_agent, obs.as_ref().map(|o| o.tool.as_str())) {
            ("", Some(obs_tool)) => obs_tool.to_string(),
            ("acp", Some(obs_tool)) if obs_tool.starts_with("acp:") => obs_tool.to_string(),
            ("", None) => String::new(),
            (a, _) => a.to_string(),
        };
        let link = NoteSessionLink {
            id: format!("l-{}", &uuid::Uuid::new_v4().to_string()[..10]),
            vault_id: vault_id.to_string(),
            rel_path: rel_path.to_string(),
            host_id: host_id.to_string(),
            session_id: session_id.to_string(),
            role: role.to_string(),
            title_snapshot,
            tool_snapshot,
            created_at: now_ms(),
        };
        self.store.upsert_link(&link)?;
        self.emit_changed("links", Some(vault_id), Some(rel_path));
        Ok(link)
    }

    pub(crate) fn cmd_links_add(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel_path = ensure_note_path(&req_str(args, "path")?)?;
        let host_id = req_str(args, "hostId")?;
        let session_id = req_str(args, "sessionId")?;
        let role = args["role"].as_str().unwrap_or("");
        let parsed_arg_agent = extract_session_agent(args);
        let link = self.link_session_internal(
            &vault.id,
            &rel_path,
            &host_id,
            &session_id,
            role,
            args["title"].as_str(),
            Some(parsed_arg_agent.as_str()),
        )?;
        Ok(serde_json::to_value(link)?)
    }

    fn cmd_links_remove(&self, args: &Value) -> Result<Value> {
        if let Some(id) = args["id"].as_str().filter(|s| !s.trim().is_empty()) {
            let removed = self.store.remove_link_by_id(id)?;
            if let Some((vid, rp)) = removed {
                self.emit_changed("links", Some(&vid), Some(&rp));
                return Ok(json!({ "removed": true }));
            }
            return Ok(json!({ "removed": false }));
        }
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel_path = ensure_note_path(&req_str(args, "path")?)?;
        let host_id = req_str(args, "hostId")?;
        let session_id = req_str(args, "sessionId")?;
        let removed = self.store.remove_link(&vault.id, &rel_path, &host_id, &session_id)?;
        if removed {
            self.emit_changed("links", Some(&vault.id), Some(&rel_path));
        }
        Ok(json!({ "removed": removed }))
    }

    fn cmd_history_list(&self, args: &Value) -> Result<Value> {
        let vault = self.resolve_vault(args["vaultId"].as_str())?;
        let rel_path = ensure_note_path(&req_str(args, "path")?)?;
        let is_nb = notebook::is_notebook_path(&rel_path);
        let limit = args["limit"].as_u64().unwrap_or(30) as usize;
        let rows = self.store.list_history_for_note(&vault.id, &rel_path, limit)?;
        let entries: Vec<Value> = rows
            .into_iter()
            .filter_map(|e| {
                let before = e.before_raw?;
                let preview: String = if is_nb {
                    let indexed = notebook::index_notebook_from_raw_with_times(
                        &vault.id,
                        &rel_path,
                        &before,
                        before.len() as u64,
                        e.created_at,
                        e.created_at,
                        false,
                    );
                    if !indexed.meta.excerpt.is_empty() {
                        indexed.meta.excerpt
                    } else {
                        format!("Notebook ({} cells)", indexed.meta.cell_count.unwrap_or(0))
                    }
                } else if html::is_html_path(&rel_path) {
                    let indexed = html::index_html_from_raw_with_times(
                        &vault.id,
                        &rel_path,
                        &before,
                        before.len() as u64,
                        e.created_at,
                        e.created_at,
                        false,
                    );
                    if !indexed.meta.excerpt.is_empty() {
                        indexed.meta.excerpt
                    } else {
                        format!("HTML ({})", indexed.meta.title)
                    }
                } else if canvas::is_canvas_path(&rel_path) {
                    let indexed = canvas::index_canvas_from_raw_with_times(
                        &vault.id,
                        &rel_path,
                        &before,
                        before.len() as u64,
                        e.created_at,
                        e.created_at,
                        false,
                    );
                    if !indexed.meta.excerpt.is_empty() {
                        indexed.meta.excerpt
                    } else {
                        format!("Canvas ({})", indexed.meta.title)
                    }
                } else {
                    let (_, body, _, _) = split_frontmatter(&before);
                    body.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(140)
                        .collect()
                };
                Some(json!({
                    "undoId": e.undo_id,
                    "kind": e.kind,
                    "actor": e.actor,
                    "createdAt": e.created_at,
                    "preview": preview,
                    "bytes": before.len(),
                }))
            })
            .collect();
        Ok(json!({ "entries": entries }))
    }

    fn cmd_history_restore(&self, args: &Value) -> Result<Value> {
        let undo_id = req_str(args, "undoId")?;
        let Some(entry) = self.store.get_history(&undo_id)? else {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.undoNotFound",
                "Snapshot not found",
            ));
        };
        let Some(target_raw) = entry.before_raw else {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.undoNotFound",
                "Snapshot has no restorable content",
            ));
        };
        let vault = self.resolve_vault(Some(&entry.vault_id))?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let rel_path = ensure_note_path(&entry.rel_path)?;
        let is_nb = notebook::is_notebook_path(&rel_path);
        let full = resolve_in_vault(Path::new(&vault.root_path), &rel_path, false)?;
        let prev_disk = std::fs::read_to_string(&full).ok();
        let restored_raw = if is_nb {
            notebook::restore_history_snapshot(&target_raw, prev_disk.as_deref())?
        } else if canvas::is_canvas_path(&rel_path) {
            let normalized = canvas::validate_and_normalize_canvas(&target_raw)?;
            let cycle = {
                let g = self.indexes.read().unwrap();
                g.get(&vault.id)
                    .and_then(|idx| canvas::detect_canvas_cycle(idx, &rel_path, &normalized))
            };
            if let Some(chain) = cycle {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.canvasCycle",
                    format!("Cannot restore canvas snapshot: cyclic reference detected ({})", chain.join(" -> ")),
                ));
            }
            normalized
        } else {
            target_raw
        };
        atomic_write(&full, restored_raw.as_bytes())?;
        let backup_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
        if let Some(cur) = prev_disk {
            if cur != restored_raw {
                let hist_before = if is_nb {
                    notebook::strip_outputs_for_history(&cur)
                } else {
                    cur
                };
                let hist_after = if is_nb {
                    notebook::strip_outputs_for_history(&restored_raw)
                } else {
                    restored_raw
                };
                let _ = self.store.push_history(&HistoryEntry {
                    undo_id: backup_id.clone(),
                    vault_id: vault.id.clone(),
                    kind: "overwrite".into(),
                    rel_path: rel_path.clone(),
                    from_path: None,
                    before_raw: Some(hist_before),
                    after_raw: Some(hist_after),
                    asset_rel_path: None,
                    before_asset_base64: None,
                    after_asset_base64: None,
                    actor: "restore".into(),
                    created_at: now_ms(),
                });
                if is_nb {
                    self.trim_notebook_history(&vault.id, &rel_path);
                }
            }
        }
        let sessions = self.store.links_for_note(&vault.id, &rel_path)?;
        let detail = self.get_detail_after_refresh(&vault, &rel_path, sessions)?;
        self.emit_changed("note", Some(&vault.id), Some(&rel_path));
        Ok(json!({ "note": detail, "undoId": backup_id }))
    }

    pub(crate) fn cmd_undo(&self, args: &Value) -> Result<Value> {
        let undo_id = req_str(args, "undoId")?;
        let Some(entry) = self.store.get_history(&undo_id)? else {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.undoNotFound",
                "Undo record not found or already applied",
            ));
        };
        let vault = self.resolve_vault(Some(&entry.vault_id))?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let root = Path::new(&vault.root_path);
        match entry.kind.as_str() {
            "board_overwrite" => {
                let asset_rel = entry.asset_rel_path.as_deref().unwrap_or(&entry.rel_path);
                if self.is_board_locked(&vault.id, asset_rel) {
                    bail!(AppError::coded(
                        error_codes::CONFLICT,
                        "notes.boardLocked",
                        "Whiteboard is currently open in the editor; close it before undoing.",
                    ));
                }
                let asset_full = resolve_in_vault(root, asset_rel, false)?;
                if let (Ok(cur), Some(exp_b64)) = (std::fs::read(&asset_full), entry.after_asset_base64.as_deref()) {
                    if let Ok(exp) = base64::engine::general_purpose::STANDARD.decode(exp_b64) {
                        if cur != exp {
                            bail!(AppError::coded(
                                error_codes::CONFLICT,
                                "notes.undoConflict",
                                "Whiteboard was modified after that edit; cannot undo automatically",
                            ));
                        }
                    }
                }
                if let Some(prev_b64) = entry.before_asset_base64.as_deref() {
                    let prev_bytes = base64::engine::general_purpose::STANDARD.decode(prev_b64)?;
                    atomic_write(&asset_full, &prev_bytes)?;
                }
                self.store.delete_history(&undo_id)?;
                self.emit_changed("asset", Some(&vault.id), Some(asset_rel));
                return Ok(json!({ "undone": true, "vaultId": vault.id, "path": asset_rel, "kind": "board_overwrite" }));
            }
            "board_create" => {
                // Pre-flight check 1: verify board lock and ensure the created board was not modified afterwards
                let asset_remove_opt = if let Some(asset_rel) = entry.asset_rel_path.as_deref() {
                    if self.is_board_locked(&vault.id, asset_rel) {
                        bail!(AppError::coded(
                            error_codes::CONFLICT,
                            "notes.boardLocked",
                            "Whiteboard is currently open in the editor; close it before undoing.",
                        ));
                    }
                    let asset_full = resolve_in_vault(root, asset_rel, false)?;
                    if asset_full.exists() {
                        if let Some(exp_b64) = entry.after_asset_base64.as_deref() {
                            let exp = base64::engine::general_purpose::STANDARD.decode(exp_b64)?;
                            let cur = std::fs::read(&asset_full)?;
                            if cur != exp {
                                bail!(AppError::coded(
                                    error_codes::CONFLICT,
                                    "notes.undoConflict",
                                    "Whiteboard was modified after creation; cannot undo automatically",
                                ));
                            }
                        }
                    }
                    Some((asset_rel, asset_full))
                } else {
                    None
                };

                // Pre-flight check 2: verify host note was not modified before touching disk
                let note_restore_opt = if let (Some(prev_raw), Some(exp_raw)) =
                    (entry.before_raw.as_deref(), entry.after_raw.as_deref())
                {
                    let note_rel = ensure_markdown_path(&entry.rel_path)?;
                    let note_full = resolve_in_vault(root, &note_rel, false)?;
                    if let Ok(cur) = std::fs::read_to_string(&note_full) {
                        if cur != exp_raw {
                            bail!(AppError::coded(
                                error_codes::CONFLICT,
                                "notes.undoConflict",
                                "Note was modified after whiteboard creation; cannot undo automatically",
                            ));
                        }
                    }
                    Some((note_rel, note_full, prev_raw))
                } else {
                    None
                };

                if let Some((note_rel, note_full, prev_raw)) = note_restore_opt {
                    atomic_write(&note_full, prev_raw.as_bytes())?;
                    self.refresh_vault_paths(&vault, &[note_rel.as_str()])?;
                    self.emit_changed("note", Some(&vault.id), Some(&note_rel));
                }
                if let Some((asset_rel, asset_full)) = asset_remove_opt {
                    if asset_full.exists() {
                        std::fs::remove_file(&asset_full)?;
                    }
                    self.emit_changed("asset", Some(&vault.id), Some(asset_rel));
                }
                self.store.delete_history(&undo_id)?;
                return Ok(json!({ "undone": true, "vaultId": vault.id, "path": entry.rel_path, "kind": "board_create" }));
            }
            _ => {}
        }
        let rel_path = ensure_note_path(&entry.rel_path)?;
        let is_nb = notebook::is_notebook_path(&rel_path);
        let full = resolve_in_vault(root, &rel_path, false)?;
        let matches_expected = |cur: &str, exp: &str| -> bool {
            cur == exp || (is_nb && notebook::strip_outputs_for_history(cur) == exp)
        };
        match entry.kind.as_str() {
            "create" => {
                if let (Ok(cur), Some(exp)) = (std::fs::read_to_string(&full), entry.after_raw.as_deref()) {
                    if !matches_expected(&cur, exp) {
                        bail!(AppError::coded(
                            error_codes::CONFLICT,
                            "notes.undoConflict",
                            "Note was modified after creation; cannot undo automatically",
                        ));
                    }
                    let _ = std::fs::remove_file(&full);
                }
            }
            "overwrite" => {
                let cur_opt = std::fs::read_to_string(&full).ok();
                if let (Some(cur), Some(exp)) = (cur_opt.as_deref(), entry.after_raw.as_deref()) {
                    if !matches_expected(cur, exp) {
                        bail!(AppError::coded(
                            error_codes::CONFLICT,
                            "notes.undoConflict",
                            "Note was modified after that edit; cannot undo automatically",
                        ));
                    }
                }
                if let Some(prev) = entry.before_raw {
                    let restored = if is_nb {
                        notebook::restore_history_snapshot(&prev, cur_opt.as_deref())?
                    } else if canvas::is_canvas_path(&rel_path) {
                        let normalized = canvas::validate_and_normalize_canvas(&prev)?;
                        let cycle = {
                            let g = self.indexes.read().unwrap();
                            g.get(&vault.id)
                                .and_then(|idx| canvas::detect_canvas_cycle(idx, &rel_path, &normalized))
                        };
                        if let Some(chain) = cycle {
                            bail!(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "notes.canvasCycle",
                                format!("Cannot undo canvas edit: cyclic reference detected ({})", chain.join(" -> ")),
                            ));
                        }
                        normalized
                    } else {
                        prev
                    };
                    atomic_write(&full, restored.as_bytes())?;
                }
            }
            "delete" => {
                if full.exists() {
                    bail!(AppError::coded(
                        error_codes::CONFLICT,
                        "notes.undoConflict",
                        "A note already exists at the original path",
                    ));
                }
                if canvas::is_canvas_path(&rel_path) {
                    let candidate_raw = entry
                        .from_path
                        .as_deref()
                        .filter(|p| p.starts_with(".trash/"))
                        .and_then(|tp| resolve_in_vault(root, tp, true).ok())
                        .and_then(|tf| std::fs::read_to_string(tf).ok())
                        .or_else(|| entry.before_raw.clone());
                    if let Some(raw_c) = candidate_raw {
                        let cycle = {
                            let g = self.indexes.read().unwrap();
                            g.get(&vault.id)
                                .and_then(|idx| canvas::detect_canvas_cycle(idx, &rel_path, &raw_c))
                        };
                        if let Some(chain) = cycle {
                            bail!(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "notes.canvasCycle",
                                format!("Cannot undo canvas delete: cyclic reference detected ({})", chain.join(" -> ")),
                            ));
                        }
                    }
                }
                // Prefer moving the lossless trashed file back when still present (preserves large notebook outputs)
                let mut restored_from_trash = false;
                if let Some(trash_rel) = entry.from_path.as_deref().filter(|p| p.starts_with(".trash/")) {
                    if let Ok(trash_full) = resolve_in_vault(root, trash_rel, true) {
                        if trash_full.is_file() {
                            if let Some(p) = full.parent() {
                                let _ = std::fs::create_dir_all(p);
                            }
                            if std::fs::rename(&trash_full, &full).is_ok() {
                                restored_from_trash = true;
                            } else {
                                let _ = std::fs::remove_file(&trash_full);
                            }
                        }
                    }
                    let _ = self.store.rename_note_links(&vault.id, trash_rel, &rel_path);
                }
                if !restored_from_trash {
                    if let Some(prev) = entry.before_raw {
                        let restored = if is_nb {
                            notebook::restore_history_snapshot(&prev, None)?
                        } else {
                            prev
                        };
                        atomic_write(&full, restored.as_bytes())?;
                    }
                }
            }
            _ => {}
        }
        self.store.delete_history(&undo_id)?;
        let mut force_refs: Vec<&str> = vec![rel_path.as_str()];
        if let Some(ref fp) = entry.from_path {
            force_refs.push(fp.as_str());
        }
        self.refresh_vault_paths(&vault, &force_refs)?;
        self.emit_changed("note", Some(&vault.id), Some(&entry.rel_path));
        Ok(json!({ "undone": true, "vaultId": vault.id, "path": entry.rel_path }))
    }

    fn cmd_resolve_pending(&self, args: &Value) -> Result<Value> {
        let pending_id = req_str(args, "pendingId")?;
        let approve = args["approve"].as_bool().unwrap_or(false);
        let Some(pw) = self.store.get_pending(&pending_id)? else {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.pendingNotFound",
                "Pending write not found",
            ));
        };
        if !approve {
            self.store.delete_pending(&pending_id)?;
            self.emit_changed("pending", Some(&pw.vault_id), Some(&pw.rel_path));
            return Ok(json!({ "applied": false }));
        }
        let vault = self.resolve_vault(Some(&pw.vault_id))?;
        let lock = self.vault_write_lock(&vault.id);
        let _w = lock.lock().unwrap();
        let force = args["force"].as_bool().unwrap_or(false);
        let res = match pw.op.as_str() {
            "delete" => {
                if !force {
                    if let Some(ref base_etag) = pw.base_etag {
                        let (_, disk_etag) = self.get_raw_file_with_etag(&vault, &pw.rel_path)?;
                        if &disk_etag != base_etag {
                            return Err(AppError::coded(
                                error_codes::CONFLICT,
                                "notes.conflict",
                                "Note was modified externally on disk",
                            )
                            .param("diskEtag", disk_etag)
                            .into());
                        }
                    }
                }
                self.delete_locked(&vault, &json!({ "vaultId": vault.id, "path": pw.rel_path }), "user")?
            }
            "patch_board" => {
                let asset_rel = pw.asset_rel_path.as_deref().unwrap_or(&pw.rel_path);
                let b64 = pw.proposed_asset_base64.as_deref().ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidPending", "Missing staged whiteboard image")
                })?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
                validate_board_png_size(&bytes)?;
                if self.is_board_locked(&vault.id, asset_rel) {
                    bail!(AppError::coded(
                        error_codes::CONFLICT,
                        "notes.boardLocked",
                        "Whiteboard is currently open in the editor; close it before accepting AI changes.",
                    ));
                }
                let (_, full, prev_bytes, _) = resolve_existing_image_asset(&vault, Some(&pw.rel_path), asset_rel)?;
                if !force {
                    if let Some(ref exp_sha) = pw.base_asset_sha256 {
                        let cur_sha = Self::bytes_sha256_hex(&prev_bytes);
                        if &cur_sha != exp_sha {
                            bail!(AppError::coded(
                                error_codes::CONFLICT,
                                "notes.boardConflict",
                                "Whiteboard was modified on disk since this proposal was created",
                            ));
                        }
                    }
                }
                atomic_write(&full, &bytes)?;
                let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                let _ = self.store.push_history(&HistoryEntry {
                    undo_id: undo_id.clone(),
                    vault_id: vault.id.clone(),
                    kind: "board_overwrite".into(),
                    rel_path: pw.rel_path.clone(),
                    from_path: None,
                    before_raw: None,
                    after_raw: None,
                    asset_rel_path: Some(asset_rel.to_string()),
                    before_asset_base64: Some(base64::engine::general_purpose::STANDARD.encode(&prev_bytes)),
                    after_asset_base64: Some(b64.to_string()),
                    actor: "user".into(),
                    created_at: now_ms(),
                });
                self.emit_changed("asset", Some(&vault.id), Some(asset_rel));
                json!({ "relPath": asset_rel, "undoId": undo_id })
            }
            "create_board" => {
                let asset_rel = pw.asset_rel_path.as_deref().ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidPending", "Missing staged whiteboard path")
                })?;
                let b64 = pw.proposed_asset_base64.as_deref().ok_or_else(|| {
                    AppError::coded(error_codes::INVALID_PARAMS, "notes.invalidPending", "Missing staged whiteboard image")
                })?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
                validate_board_png_size(&bytes)?;
                let root = Path::new(&vault.root_path);
                let asset_full = resolve_in_vault(root, asset_rel, false)?;
                let mut before_note: Option<String> = None;
                let mut after_note: Option<String> = None;
                let mut note_rel_clean: Option<String> = None;
                let next_raw_opt = args["editedRaw"].as_str().or(pw.proposed_raw.as_deref());
                if let Some(next_raw) = next_raw_opt {
                    let clean_np = ensure_markdown_path(&pw.rel_path)?;
                    let note_full = resolve_in_vault(root, &clean_np, false)?;
                    let (disk_raw, disk_etag) = self.get_raw_file_with_etag(&vault, &clean_np)?;
                    if !force {
                        let expected = args["expectedEtag"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or(pw.base_etag.as_deref());
                        if let Some(exp_etag) = expected {
                            if disk_etag != exp_etag {
                                return Err(AppError::coded(
                                    error_codes::CONFLICT,
                                    "notes.conflict",
                                    "Note was modified externally on disk",
                                )
                                .param("diskEtag", disk_etag)
                                .into());
                            }
                        }
                    }
                    atomic_write(&asset_full, &bytes)?;
                    atomic_write(&note_full, next_raw.as_bytes())?;
                    before_note = Some(disk_raw);
                    after_note = Some(next_raw.to_string());
                    note_rel_clean = Some(clean_np);
                } else {
                    atomic_write(&asset_full, &bytes)?;
                }
                let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                let board_actor = if !pw.session_id.is_empty() {
                    format!("ai:{}:{}", pw.host_id, pw.session_id)
                } else {
                    "user".to_string()
                };
                let _ = self.store.push_history(&HistoryEntry {
                    undo_id: undo_id.clone(),
                    vault_id: vault.id.clone(),
                    kind: "board_create".into(),
                    rel_path: note_rel_clean.clone().unwrap_or_else(|| asset_rel.to_string()),
                    from_path: None,
                    before_raw: before_note,
                    after_raw: after_note,
                    asset_rel_path: Some(asset_rel.to_string()),
                    before_asset_base64: None,
                    after_asset_base64: Some(b64.to_string()),
                    actor: board_actor,
                    created_at: now_ms(),
                });
                if !pw.session_id.is_empty() {
                    self.record_session_board_creation(&vault.id, asset_rel, &pw.host_id, &pw.session_id);
                }
                self.emit_changed("asset", Some(&vault.id), Some(asset_rel));
                if let Some(ref np) = note_rel_clean {
                    let _ = self.refresh_vault_paths(&vault, &[np.as_str()]);
                    self.emit_changed("note", Some(&vault.id), Some(np));
                }
                json!({ "relPath": asset_rel, "notePath": note_rel_clean, "undoId": undo_id })
            }
            "create" => {
                let target_rel = ensure_note_path(&pw.rel_path)?;
                let is_nb = notebook::is_notebook_path(&target_rel);
                let raw = args["editedRaw"]
                    .as_str()
                    .or(pw.proposed_raw.as_deref())
                    .unwrap_or("");
                let root = Path::new(&vault.root_path);
                let target_full = resolve_in_vault(root, &target_rel, false)?;
                let existed = target_full.exists();
                if existed && !force {
                    return Err(AppError::coded(
                        error_codes::CONFLICT,
                        "notes.conflict",
                        format!("A note already exists at: {target_rel}"),
                    )
                    .into());
                }
                let prev_disk = if existed {
                    std::fs::read_to_string(&target_full).ok()
                } else {
                    None
                };
                let final_raw = if is_nb {
                    if raw.len() > notebook::MAX_NOTEBOOK_BYTES {
                        bail!(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "notes.notebookTooLarge",
                            "Notebook exceeds 20 MiB size limit",
                        ));
                    }
                    let rehydrated = notebook::rehydrate_outputs_from_disk(raw, prev_disk.as_deref())?;
                    if rehydrated.len() > notebook::MAX_NOTEBOOK_BYTES {
                        bail!(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "notes.notebookTooLarge",
                            "Notebook exceeds 20 MiB size limit",
                        ));
                    }
                    rehydrated
                } else if canvas::is_canvas_path(&target_rel) {
                    let normalized = canvas::validate_and_normalize_canvas(raw)?;
                    let cycle = {
                        let g = self.indexes.read().unwrap();
                        g.get(&vault.id)
                            .and_then(|idx| canvas::detect_canvas_cycle(idx, &target_rel, &normalized))
                    };
                    if let Some(chain) = cycle {
                        bail!(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "notes.canvasCycle",
                            format!("Canvas file card cycle detected: {}", chain.join(" -> ")),
                        ));
                    }
                    normalized
                } else {
                    if raw.len() > MAX_NOTE_BYTES {
                        bail!(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "notes.tooLarge",
                            "Note exceeds 2 MiB size limit",
                        ));
                    }
                    raw.to_string()
                };
                atomic_write(&target_full, final_raw.as_bytes())?;
                let undo_id = format!("u-{}", &uuid::Uuid::new_v4().to_string()[..10]);
                let hist_before = prev_disk.map(|s| {
                    if is_nb {
                        notebook::strip_outputs_for_history(&s)
                    } else {
                        s
                    }
                });
                let hist_after = if is_nb {
                    notebook::strip_outputs_for_history(&final_raw)
                } else {
                    final_raw
                };
                let _ = self.store.push_history(&HistoryEntry {
                    undo_id: undo_id.clone(),
                    vault_id: vault.id.clone(),
                    kind: if existed { "overwrite" } else { "create" }.into(),
                    rel_path: target_rel.clone(),
                    from_path: None,
                    before_raw: hist_before,
                    after_raw: Some(hist_after),
                    asset_rel_path: None,
                    before_asset_base64: None,
                    after_asset_base64: None,
                    actor: "user".into(),
                    created_at: now_ms(),
                });
                if is_nb {
                    self.trim_notebook_history(&vault.id, &target_rel);
                }
                if let Some(ref role) = pw.link_role {
                    if !role.trim().is_empty() && !pw.session_id.is_empty() {
                        let _ = self.link_session_internal(
                            &vault.id,
                            &target_rel,
                            &pw.host_id,
                            &pw.session_id,
                            role,
                            None,
                            None,
                        );
                    }
                }
                let sessions = self.store.links_for_note(&vault.id, &target_rel)?;
                let detail = self.get_detail_after_refresh(&vault, &target_rel, sessions)?;
                self.emit_changed("note", Some(&vault.id), Some(&target_rel));
                json!({ "note": detail, "created": !existed, "undoId": undo_id })
            }
            _ => {
                let raw = args["editedRaw"]
                    .as_str()
                    .or(pw.proposed_raw.as_deref())
                    .unwrap_or("");
                let mut save_args = json!({ "vaultId": vault.id, "path": pw.rel_path, "raw": raw });
                if !force {
                    let expected = args["expectedEtag"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or(pw.base_etag.as_deref());
                    if let Some(etag) = expected {
                        save_args["expectedEtag"] = json!(etag);
                    }
                }
                self.save_locked(&vault, &save_args, "user")?
            }
        };
        // Delete pending record only AFTER disk mutation succeeds so failures never lose the staged proposal
        self.store.delete_pending(&pending_id)?;
        self.emit_changed("pending", Some(&vault.id), Some(&pw.rel_path));
        Ok(json!({ "applied": true, "result": res }))
    }

    fn cmd_pending_list(&self, args: &Value) -> Result<Value> {
        let vid = args["vaultId"].as_str().filter(|s| !s.is_empty());
        let path = args["path"].as_str().filter(|s| !s.is_empty());
        let list: Vec<PendingWrite> = self
            .store
            .list_pending()?
            .into_iter()
            .filter(|pw| vid.map_or(true, |v| pw.vault_id == v) && path.map_or(true, |p| pw.rel_path == p))
            .collect();
        Ok(json!({ "pending": list }))
    }

    fn cmd_session_policy_set(&self, args: &Value) -> Result<Value> {
        let host = req_str(args, "hostId")?;
        let sid = req_str(args, "sessionId")?;
        let mut map = self.session_policies.lock().unwrap();
        match args.get("policy").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            Some(wp) if matches!(wp, "direct" | "confirm" | "readonly") => {
                map.insert((host, sid), wp.to_string());
                Ok(json!({ "ok": true, "policy": wp }))
            }
            Some(other) => bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                "notes.invalidWritePolicy",
                format!("Unsupported writePolicy: {other}"),
            )),
            None => {
                map.remove(&(host, sid));
                Ok(json!({ "ok": true, "policy": Value::Null }))
            }
        }
    }

    fn cmd_settings_set(&self, args: &Value) -> Result<Value> {
        let mut s = self.store.get_settings()?;
        if let Some(v) = args["mcpEnabled"].as_bool() {
            s.mcp_enabled = v;
        }
        if let Some(wp) = args["writePolicy"].as_str() {
            if matches!(wp, "direct" | "confirm" | "readonly") {
                s.write_policy = wp.to_string();
            } else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidWritePolicy",
                    format!("Unsupported writePolicy: {wp}"),
                ));
            }
        }
        if let Some(vid) = args["activeVaultId"].as_str() {
            let _ = self.resolve_vault(Some(vid))?;
            s.active_vault_id = Some(vid.to_string());
        }
        if let Some(v) = args["artifactEnabled"].as_bool() {
            s.artifact_enabled = v;
        }
        if let Some(avid_val) = args.get("artifactVaultId") {
            if avid_val.is_null() {
                s.artifact_vault_id = None;
            } else if let Some(vid) = avid_val.as_str() {
                let trimmed = vid.trim();
                if trimmed.is_empty() {
                    s.artifact_vault_id = None;
                } else {
                    let _ = self.resolve_vault(Some(trimmed))?;
                    s.artifact_vault_id = Some(trimmed.to_string());
                }
            } else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidParams",
                    "artifactVaultId must be a string or null",
                ));
            }
        }
        if let Some(folder_raw) = args["artifactFolder"].as_str() {
            let clean = normalize_folder(folder_raw)?;
            if clean.is_empty() || clean.split('/').any(|seg| seg.starts_with('.')) {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidPath",
                    "artifactFolder must be a non-empty, non-hidden vault-relative folder",
                ));
            }
            s.artifact_folder = clean;
        }
        if let Some(gb) = args["artifactGroupBy"].as_str() {
            if matches!(gb, "project" | "date" | "flat") {
                s.artifact_group_by = gb.to_string();
            } else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidParams",
                    format!("Unsupported artifactGroupBy: {gb}"),
                ));
            }
        }
        if let Some(wm) = args["artifactWriteMode"].as_str() {
            if matches!(wm, "direct" | "followPolicy") {
                s.artifact_write_mode = wm.to_string();
            } else {
                bail!(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "notes.invalidParams",
                    format!("Unsupported artifactWriteMode: {wm}"),
                ));
            }
        }
        if let Some(v) = args["allowArtifactsInPlan"].as_bool() {
            s.allow_artifacts_in_plan = v;
        }
        self.store.save_settings(&s)?;
        self.emit_changed("settings", s.active_vault_id.as_deref(), None);
        Ok(serde_json::to_value(s)?)
    }

    fn trim_notebook_history(&self, vault_id: &str, rel_path: &str) {
        let _ = self.store.trim_history_for_note(
            vault_id,
            rel_path,
            notebook::MAX_NOTEBOOK_HISTORY_PER_FILE,
        );
    }

    pub(crate) fn get_detail_after_refresh(
        &self,
        vault: &VaultConfig,
        rel_path: &str,
        sessions: Vec<NoteSessionLink>,
    ) -> Result<NoteDetail> {
        self.refresh_vault_paths(vault, &[rel_path])?;
        let idx_arc = self.indexes.read().unwrap().get(&vault.id).cloned();
        let empty = VaultIndex::default();
        let idx = idx_arc.as_deref().unwrap_or(&empty);
        idx.detail_with_opts(vault, rel_path, sessions, None, false)
    }

    pub(crate) fn read_linked_note_summaries(&self, vault: &VaultConfig, outlinks: &[crate::types::OutlinkRef]) -> Vec<Value> {
        let g = self.indexes.read().unwrap();
        let Some(idx) = g.get(&vault.id) else {
            return vec![];
        };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for l in outlinks {
            let Some(rp) = &l.resolved_path else { continue };
            if !seen.insert(rp.clone()) {
                continue;
            }
            if let Some(n) = idx.notes.get(rp) {
                out.push(json!({
                    "path": n.meta.path,
                    "title": n.meta.title,
                    "status": n.meta.status,
                    "tags": n.meta.tags,
                    "excerpt": n.meta.excerpt,
                }));
            }
            if out.len() >= 12 {
                break;
            }
        }
        out
    }

    pub(crate) fn queue_pending_write(&self, pw: PendingWrite) -> Result<()> {
        self.store.push_pending(&pw)?;
        self.emit_changed("pending", Some(&pw.vault_id), Some(&pw.rel_path));
        Ok(())
    }

    pub(crate) fn get_raw_file_with_etag(&self, vault: &VaultConfig, rel_path: &str) -> Result<(String, String)> {
        let clean = ensure_note_path(rel_path)?;
        let is_nb = notebook::is_notebook_path(&clean);
        let is_canvas = canvas::is_canvas_path(&clean);
        let max_bytes = max_bytes_for_note_path(&clean);
        let full = resolve_in_vault(Path::new(&vault.root_path), &clean, false)?;
        let md = std::fs::metadata(&full).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {clean}"),
            )
        })?;
        if !md.is_file() {
            bail!(AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {clean}"),
            ));
        }
        if md.len() as usize > max_bytes {
            bail!(AppError::coded(
                error_codes::INVALID_PARAMS,
                if is_nb { "notes.notebookTooLarge" } else { "notes.tooLarge" },
                if is_nb {
                    "Notebook exceeds 20 MiB size limit"
                } else if is_canvas {
                    "Canvas exceeds 5 MiB size limit"
                } else {
                    "Note exceeds 2 MiB size limit"
                },
            ));
        }
        let bytes = std::fs::read(&full).map_err(|_| {
            AppError::coded(
                error_codes::NOT_FOUND,
                "notes.notFound",
                format!("Note not found: {clean}"),
            )
        })?;
        let etag = make_etag(crate::vault::meta_mtime_ms(&md), &bytes);
        let raw = String::from_utf8_lossy(&bytes).to_string();
        Ok((raw, etag))
    }

    pub(crate) fn parse_meta_for_path(&self, vault: &VaultConfig, rel_path: &str) -> Option<NoteMeta> {
        let clean = ensure_note_path(rel_path).ok()?;
        let max_bytes = max_bytes_for_note_path(&clean);
        let full = resolve_in_vault(Path::new(&vault.root_path), &clean, false).ok()?;
        let md = std::fs::metadata(&full).ok()?;
        if !md.is_file() || md.len() as usize > max_bytes {
            return None;
        }
        let raw = std::fs::read_to_string(&full).ok()?;
        Some(index_note_from_raw(&vault.id, &clean, &raw, &md, false).meta)
    }
}

/// Synchronize the embedded title inside an `.html`/`.htm` (`<title>`) or `.ipynb`
/// (`metadata.yi_console.title`) file after a rename so `NoteMeta.title` reflects the new name.
/// Returns `Ok(true)` if the file on disk was updated.
fn sync_embedded_title_on_disk(
    path: &Path,
    doc_kind: &str,
    target_title: &str,
    fallback_stem: &str,
) -> Result<bool> {
    let max_bytes = match doc_kind {
        "html" => html::MAX_HTML_BYTES,
        "notebook" => notebook::MAX_NOTEBOOK_BYTES,
        _ => return Ok(false),
    };
    let md = std::fs::metadata(path)?;
    if !md.is_file() || md.len() as usize > max_bytes {
        return Ok(false);
    }
    let bytes = std::fs::read(path)?;
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        return Ok(false);
    };
    let updated = match doc_kind {
        "html" => html::set_html_title(raw, target_title, fallback_stem),
        "notebook" => notebook::sync_notebook_title(raw, target_title, fallback_stem)?,
        _ => None,
    };
    let Some(next_raw) = updated else {
        return Ok(false);
    };
    if next_raw.len() > max_bytes {
        return Ok(false);
    }
    atomic_write(path, next_raw.as_bytes())?;
    Ok(true)
}

fn is_same_fs_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(ca), Ok(cb)) => ca == cb,
            _ => false,
        }
    }
}

#[derive(Default)]
struct TrashPurgeStats {
    deleted_notes: usize,
    deleted_files: usize,
    skipped_symlinks: usize,
    deleted_note_paths: Vec<String>,
}

/// Recursively remove entries inside a vault's `.trash/` directory without ever traversing symlinks
/// or directory junctions outside `.trash/`. Returns `true` if any entry was preserved.
fn purge_trash_dir_contents(
    canon_root: &Path,
    canon_trash: &Path,
    canon_dir: &Path,
    stats: &mut TrashPurgeStats,
) -> Result<bool> {
    let mut kept_any = false;
    for entry_res in std::fs::read_dir(canon_dir)? {
        let entry = entry_res?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let inside_vault = std::fs::canonicalize(&path)
                .map(|target| target.starts_with(canon_root))
                .unwrap_or(false);
            if !inside_vault {
                stats.skipped_symlinks += 1;
                kept_any = true;
                continue;
            }
            // Never traverse symlink targets; unlink only the link itself.
            if std::fs::remove_file(&path).is_err() {
                #[cfg(windows)]
                {
                    std::fs::remove_dir(&path)?;
                }
                #[cfg(not(windows))]
                {
                    stats.skipped_symlinks += 1;
                    kept_any = true;
                    continue;
                }
            }
            stats.deleted_files += 1;
            continue;
        }
        if ft.is_dir() {
            // Defend against Windows directory junctions or mounts pointing outside this trash subtree.
            let Ok(canon_child) = std::fs::canonicalize(&path) else {
                stats.skipped_symlinks += 1;
                kept_any = true;
                continue;
            };
            if !canon_child.starts_with(canon_dir) || canon_child == canon_dir {
                stats.skipped_symlinks += 1;
                kept_any = true;
                continue;
            }
            let child_kept = purge_trash_dir_contents(canon_root, canon_trash, &canon_child, stats)?;
            if child_kept {
                kept_any = true;
            } else {
                std::fs::remove_dir(&path)?;
            }
        } else {
            let rel = path
                .strip_prefix(canon_trash)
                .ok()
                .map(|p| format!(".trash/{}", p.to_string_lossy().replace('\\', "/")));
            let is_note = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_note_file_name);
            std::fs::remove_file(&path)?;
            stats.deleted_files += 1;
            if is_note {
                stats.deleted_notes += 1;
                if let Some(r) = rel {
                    stats.deleted_note_paths.push(r);
                }
            }
        }
    }
    Ok(kept_any)
}

/// Collect canonical `.trash/...` paths of note/notebook files still present on disk using directory
/// entries only (does not open file contents, so exclusively locked files are still detected).
fn collect_trash_md_paths(canon_trash: &Path, canon_dir: &Path, out: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(canon_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            let Ok(canon_child) = std::fs::canonicalize(&path) else {
                continue;
            };
            if canon_child.starts_with(canon_dir) && canon_child != canon_dir {
                collect_trash_md_paths(canon_trash, &canon_child, out);
            }
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_note_file_name)
        {
            if let Ok(rel) = path.strip_prefix(canon_trash) {
                out.insert(format!(".trash/{}", rel.to_string_lossy().replace('\\', "/")));
            }
        }
    }
}

fn is_dir_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .map(|mut it| it.next().is_none())
        .unwrap_or(false)
}

fn req_str(v: &Value, key: &str) -> Result<String> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "common.missingParam",
                format!("Missing parameter: {key}"),
            )
            .param("param", key)
            .into()
        })
}

#[cfg(test)]
mod observe_tests {
    use super::*;
    use yi_client::ClientHub;

    #[tokio::test]
    async fn observe_accepts_flat_and_wrapped_session_updated_and_links_preserve_acp_slug() {
        let dir = tempfile::tempdir().unwrap();
        let hub = ClientHub::new(
            dir.path().join("client"),
            None,
            false,
            std::sync::Arc::new(|_| {}),
        );
        let notes = crate::start(&hub, &dir.path().join("app"), "TestPC").unwrap();
        let engine = &notes.engine;
        let vault_dir = dir.path().join("vault");
        std::fs::create_dir_all(&vault_dir).unwrap();
        std::fs::write(vault_dir.join("note.md"), "# Note\n").unwrap();
        let added = engine
            .command(
                "notes.vaults.add",
                json!({ "name": "v", "rootPath": vault_dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let vid = added["id"].as_str().unwrap().to_string();

        // Flat SessionInfo payload (the real yi-agentd wire format for session.updated)
        engine.observe(
            "local",
            "session.updated",
            &json!({
                "id": "s-flat",
                "title": "Copilot Session",
                "agent": "acp:copilot",
                "tool": "acp",
                "acpAgentId": "copilot",
                "permissionMode": "plan"
            }),
        );
        {
            let map = engine.sessions.lock().unwrap();
            let obs = map.get(&("local".into(), "s-flat".into())).expect("flat session.updated observed");
            assert_eq!(obs.title, "Copilot Session");
            assert_eq!(obs.tool, "acp:copilot");
            assert_eq!(obs.permission_mode, "plan");
        }

        // Legacy link caller sending only bare tool="acp" must preserve observed "acp:copilot"
        let link = engine
            .cmd_links_add(&json!({
                "vaultId": vid,
                "path": "note.md",
                "hostId": "local",
                "sessionId": "s-flat",
                "tool": "acp"
            }))
            .unwrap();
        assert_eq!(link["toolSnapshot"], "acp:copilot");

        // Wrapped {"session": ...} payload still works too
        engine.observe(
            "local",
            "session.updated",
            &json!({
                "session": {
                    "id": "s-wrap",
                    "title": "Wrapped",
                    "tool": "claude",
                    "permissionMode": "default"
                }
            }),
        );
        let map = engine.sessions.lock().unwrap();
        assert_eq!(
            map.get(&("local".into(), "s-wrap".into())).map(|o| o.tool.as_str()),
            Some("claude")
        );
    }
}
