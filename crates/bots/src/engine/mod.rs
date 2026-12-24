//! Daemon-hosted Bot orchestration engine: keeps enabled Bot sessions alive, evaluates L1
//! ingress rules, enforces fine-grained ActionPolicy, manages unified Interactions, dispatches
//! tasks with full local computer capabilities (files, terminal, AI browser, Computer Use),
//! and bridges built-in + external YCP v1 connectors.

mod auth;
mod commands;
mod helpers;
mod inbox;
mod interactions;
mod look_around;
mod media_guard;
mod memory;
mod outbox;
mod stream;
mod tasks;
mod tick;
mod tools;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod chaos_tests;

pub use helpers::{fence_quoted_text, now_ms};

use crate::backend::DaemonBackend;
use crate::builtin::{self, BuiltinHandle, APP_INSTANCE};
use crate::config::BotConfig;
use crate::guides::ConnectorGuide;
use crate::prompt::{self, ConnectorSummary, McpServerSummary};
use crate::store::{AsyncBotStore, SessionRef, Store};
use crate::ycp::protocol::{BindingView, InboxEvent};
use crate::ycp::{YcpGateway, DEFAULT_PORT};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use yi_proto::{error_codes, AppError};

pub(super) const GATEWAY_KV_NS: &str = "_gateway";
pub(super) const OUTBOX_ATTEMPTS: u32 = 8;
pub(super) const INTERACTION_DEFAULT_HOURS: i64 = 12;
pub(super) const RUN_HOURS: i64 = 6;
pub(super) const MAX_SOP_REVIEWS: u32 = 2;
pub(super) const ENGINE_ORIGIN: &str = "bot-engine";
pub(super) const MCP_TOOLS_CACHE_TTL_MS: i64 = 60_000;
const MAX_MCP_TOOLS_CACHE_ENTRIES: usize = 128;

#[derive(Default)]
pub(super) struct McpToolsCache {
    entries: HashMap<(String, String), (i64, Vec<crate::ycp::mcp_client::McpToolInfo>)>,
    generations: HashMap<String, u64>,
    global_gen: u64,
}

fn mcp_server_cache_fingerprint(srv: &crate::ycp::protocol::McpServerRef, allow_stdio: bool) -> String {
    use sha2::{Digest, Sha256};
    let headers: std::collections::BTreeMap<&str, &str> =
        srv.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let env: std::collections::BTreeMap<&str, &str> =
        srv.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let canonical = json!({
        "name": srv.name,
        "transport": srv.transport,
        "url": srv.url,
        "command": srv.command,
        "args": srv.args,
        "cwd": srv.cwd,
        "headers": headers,
        "env": env,
        "mount": srv.mount,
        "riskDefault": srv.risk_default,
        "source": srv.source,
        "allowStdio": allow_stdio,
    });
    let digest = Sha256::digest(canonical.to_string().as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Code-enforced trust level for the Bot's current turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(super) enum TurnTrust {
    External = 0,
    TaskReport = 1,
    Review = 2,
    #[default]
    Owner = 3,
}

impl TurnTrust {
    pub(super) fn memory_source(self) -> &'static str {
        match self {
            TurnTrust::Owner => "owner",
            TurnTrust::Review => "review",
            TurnTrust::TaskReport => "task",
            TurnTrust::External => "bot",
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Inbox {
    pub(super) text: String,
    #[serde(default)]
    pub(super) events: Vec<String>,
    pub(super) wake: bool,
    #[serde(default)]
    pub(super) owner: bool,
    #[serde(default)]
    pub(super) trust: TurnTrust,
    #[serde(default)]
    pub(super) workspaces: Vec<String>,
    #[serde(default)]
    pub(super) reviewing: Vec<String>,
    #[serde(default)]
    pub(super) run: Option<String>,
    /// Policy override granted by a matched L1 rule for events in this inbox item.
    #[serde(default)]
    pub(super) rule_policy: Option<crate::config::PolicyDecision>,
    /// Allowed task modes granted by a matched L1 rule.
    #[serde(default)]
    pub(super) allowed_task_modes: Vec<String>,
    /// True when this inbox item is a hard read-only Look Around inspection turn.
    #[serde(default)]
    pub(super) look_around: bool,
    #[serde(skip)]
    pub(super) db_id: Option<i64>,
}

impl Inbox {
    pub(super) fn note(text: String, wake: bool, trust: TurnTrust) -> Self {
        Inbox {
            text,
            events: vec![],
            wake,
            owner: trust == TurnTrust::Owner,
            trust,
            workspaces: vec![],
            reviewing: vec![],
            run: None,
            rule_policy: None,
            allowed_task_modes: vec![],
            look_around: false,
            db_id: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum SendPhase {
    #[default]
    Idle,
    WaitingStart,
    Running,
    Ended {
        status: String,
        restarted: bool,
    },
}

#[derive(Default)]
pub(super) struct BotRt {
    pub(super) status: Option<String>,
    pub(super) context: Option<f64>,
    pub(super) inbox: Vec<Inbox>,
    pub(super) starting: bool,
    pub(super) sending: bool,
    pub(super) send_phase: SendPhase,
    pub(super) error: Option<String>,
    pub(super) notes_due: bool,
    pub(super) memories_due: bool,
    pub(super) sops_due: bool,
    pub(super) compacting: bool,
    pub(super) turn_events: Vec<String>,
    pub(super) turn_trust: TurnTrust,
    pub(super) turn_workspaces: HashSet<String>,
    pub(super) turn_reviewing: Vec<String>,
    pub(super) turn_runs: Vec<String>,
    pub(super) turn_rule_policy: Option<crate::config::PolicyDecision>,
    pub(super) turn_allowed_task_modes: Vec<String>,
    pub(super) turn_connector_offers: u32,
    pub(super) turn_look_around: bool,
    pub(super) offered_connectors: Vec<String>,
    /// Last synced SHA-256 of `SOUL.md` in this Bot's active session (for zero-restart hot reload).
    pub(super) soul_sha: Option<String>,
    /// Known disk baseline of `SOUL.md` before the current turn (for anti-tamper restoration).
    pub(super) soul_baseline: Option<String>,
    /// Last synced SHA-256 of `MEMORY.md` in this Bot's active session.
    pub(super) memory_sha: Option<String>,
    /// Known disk baseline of `MEMORY.md` before the current turn (for anti-silent-delete restoration).
    pub(super) memory_baseline: Option<String>,
    /// Last synced SHA-256 of the Bot's live bound connectors & MCP servers snapshot (zero-restart hot reload).
    pub(super) connectors_sha: Option<String>,
    pub(super) routine_due: HashMap<String, (String, i64)>,
}

pub struct Engine {
    pub(super) me: Weak<Engine>,
    pub backend: Arc<dyn DaemonBackend>,
    pub store: Store,
    pub async_store: AsyncBotStore,
    pub ycp: YcpGateway,
    pub(super) builtins: Mutex<HashMap<String, Arc<BuiltinHandle>>>,
    pub(super) bots: Mutex<HashMap<String, BotRt>>,
    /// Maps in-flight starting `task_id -> (bot_id, uses_computer)` so concurrent `try_start`
    /// calls respect `maxConcurrent` and single-desktop exclusivity atomically.
    pub(super) starting_tasks: Mutex<HashMap<String, (String, bool)>>,
    pub(super) session_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(super) save_lock: tokio::sync::Mutex<()>,
    pub(super) task_busy: Mutex<HashMap<String, bool>>,
    pub(super) look_around_running: Mutex<HashSet<String>>,
    pub(super) adopting_sessions: Mutex<HashSet<String>>,
    pub(super) cleaning_bots: Mutex<HashSet<String>>,
    /// Deferred `<connector-connected>` wakes waiting for a newly started managed connector's
    /// initial YCP `initialize` handshake (connector_id -> Vec<(bot_id, connector_name)>).
    pub(super) pending_connect_notifies: Mutex<HashMap<String, Vec<(String, String)>>>,
    pub(in crate::engine) active_streams: Mutex<HashMap<String, stream::ActiveStream>>,
    pub(in crate::engine) session_to_bot: Mutex<HashMap<String, String>>,
    pub(in crate::engine) auth_sessions: auth::AuthSessionManager,
    pub(super) mcp_tools_cache: Mutex<McpToolsCache>,
    pub(in crate::engine) resync_state: AtomicU8,
    pub(in crate::engine) shutting_down: AtomicBool,
    pub(super) last_telemetry_prune_ms: AtomicI64,
    tick_stop: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

pub(super) struct CleaningBotGuard<'a> {
    engine: &'a Engine,
    bot_id: String,
}

impl Drop for CleaningBotGuard<'_> {
    fn drop(&mut self) {
        self.engine.cleaning_bots.lock().unwrap().remove(&self.bot_id);
    }
}

impl Engine {
    pub(super) fn try_acquire_cleaning_bot(&self, bot_id: &str) -> Result<CleaningBotGuard<'_>> {
        let mut guard = self.cleaning_bots.lock().unwrap();
        if !guard.insert(bot_id.to_string()) {
            return Err(AppError::busy(
                "bots.cleanupInFlight",
                "Ended task cleanup is already in progress for this Bot",
            )
            .into());
        }
        Ok(CleaningBotGuard {
            engine: self,
            bot_id: bot_id.to_string(),
        })
    }

    pub fn new(backend: Arc<dyn DaemonBackend>, store: Store) -> Arc<Engine> {
        let preferred_port = store
            .kv_get(GATEWAY_KV_NS, "port")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);
        let ycp = YcpGateway::new(backend.data_dir(), preferred_port);
        let async_store = AsyncBotStore::new(store.clone());
        Arc::new_cyclic(|me| Engine {
            me: me.clone(),
            backend,
            store,
            async_store,
            ycp,
            builtins: Mutex::new(HashMap::new()),
            bots: Mutex::new(HashMap::new()),
            starting_tasks: Mutex::new(HashMap::new()),
            session_locks: Mutex::new(HashMap::new()),
            save_lock: tokio::sync::Mutex::new(()),
            task_busy: Mutex::new(HashMap::new()),
            look_around_running: Mutex::new(HashSet::new()),
            adopting_sessions: Mutex::new(HashSet::new()),
            cleaning_bots: Mutex::new(HashSet::new()),
            pending_connect_notifies: Mutex::new(HashMap::new()),
            active_streams: Mutex::new(HashMap::new()),
            session_to_bot: Mutex::new(HashMap::new()),
            auth_sessions: auth::AuthSessionManager::default(),
            mcp_tools_cache: Mutex::new(McpToolsCache::default()),
            resync_state: AtomicU8::new(0),
            shutting_down: AtomicBool::new(false),
            last_telemetry_prune_ms: AtomicI64::new(0),
            tick_stop: Mutex::new(None),
        })
    }

    pub(super) fn arc(&self) -> Arc<Engine> {
        self.me.upgrade().expect("engine alive")
    }

    pub fn changed(&self) {
        self.backend.emit_bot_event(json!({ "type": "bots.changed" }));
    }

    /// Invalidate cached `tools/list` snapshots for `connector_id` and bump its generation counter
    /// so any in-flight `list_tools` call from before invalidation cannot write stale data back.
    pub fn invalidate_mcp_tools_cache(&self, connector_id: &str) {
        let mut cache = self.mcp_tools_cache.lock().unwrap();
        let gen = cache.generations.entry(connector_id.to_string()).or_insert(0);
        *gen = gen.wrapping_add(1);
        cache.entries.retain(|(cid, _), _| cid != connector_id);
    }

    /// Clear all cached MCP `tools/list` entries across all connectors.
    pub fn clear_mcp_tools_cache(&self) {
        let mut cache = self.mcp_tools_cache.lock().unwrap();
        cache.global_gen = cache.global_gen.wrapping_add(1);
        cache.generations.clear();
        cache.entries.clear();
    }

    /// Fetch `tools/list` for a connector MCP server with short-TTL caching (60s), generation-guarded
    /// against concurrent `notifications/mcp/list_changed`, disconnect, or global clear invalidations.
    pub(super) async fn list_mcp_tools_cached(
        &self,
        connector_id: &str,
        srv: &crate::ycp::protocol::McpServerRef,
        allow_stdio: bool,
        bypass_cache: bool,
    ) -> Result<Vec<crate::ycp::mcp_client::McpToolInfo>> {
        let fp = mcp_server_cache_fingerprint(srv, allow_stdio);
        let key = (connector_id.to_string(), fp);
        let (global_before, gen_before) = {
            let cache = self.mcp_tools_cache.lock().unwrap();
            let gg = cache.global_gen;
            let g = cache.generations.get(connector_id).copied().unwrap_or(0);
            if !bypass_cache {
                if let Some((fetched_at, tools)) = cache.entries.get(&key) {
                    if now_ms().saturating_sub(*fetched_at) < MCP_TOOLS_CACHE_TTL_MS {
                        return Ok(tools.clone());
                    }
                }
            }
            (gg, g)
        };

        let tools = crate::ycp::mcp_client::list_tools(srv, allow_stdio).await?;

        let now = now_ms();
        let mut cache = self.mcp_tools_cache.lock().unwrap();
        let gen_now = cache.generations.get(connector_id).copied().unwrap_or(0);
        if cache.global_gen == global_before && gen_now == gen_before {
            if cache.entries.len() >= MAX_MCP_TOOLS_CACHE_ENTRIES && !cache.entries.contains_key(&key) {
                cache
                    .entries
                    .retain(|_, (ts, _)| now.saturating_sub(*ts) < MCP_TOOLS_CACHE_TTL_MS);
                if cache.entries.len() >= MAX_MCP_TOOLS_CACHE_ENTRIES {
                    if let Some(oldest_key) = cache
                        .entries
                        .iter()
                        .min_by_key(|(_, (ts, _))| *ts)
                        .map(|(k, _)| k.clone())
                    {
                        cache.entries.remove(&oldest_key);
                    }
                }
            }
            cache.entries.insert(key, (now, tools.clone()));
        }
        Ok(tools)
    }

    pub(super) async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.backend.call(method, params).await
    }

    /// Start recovery, inbox reload, YCP gateway, built-in & managed connectors, enabled Bots, and 30s tick loop.
    pub fn start(&self) {
        let me = self.arc();
        let port = self.ycp.status().preferred_port;
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        *self.tick_stop.lock().unwrap() = Some(stop_tx);
        tokio::spawn(async move {
            // 1. Fail any interrupted routine runs from a prior process before reloading inbox.
            for mut r in me.store.open_runs().unwrap_or_default() {
                r.state = "failed".into();
                r.summary = "Interrupted: daemon restarted".into();
                r.ended_at = Some(now_ms());
                let _ = me.store.save_run(&r);
            }
            // 2. Restore persisted inbox items and prune sessions of deleted Bots before accepting new events.
            me.load_persisted_inbox();
            me.prune_deleted_bot_sessions().await;
            // 3. Materialize bundled first-party connectors, then start YCP gateway and connectors.
            let _ = crate::ycp::ensure_bundled_extensions(&me.backend.data_dir());
            me.ycp.start_ws(me.clone(), port).await;
            me.start_all_builtins();
            me.start_all_managed_externals();
            for b in me.store.bots().unwrap_or_default() {
                if b.config.enabled {
                    let e = me.clone();
                    let bid = b.config.id.clone();
                    tokio::spawn(async move {
                        let _ = e.ensure_session(&bid).await;
                    });
                }
            }
            me.changed();

            // 4. Start periodic 30s maintenance tick strictly after initial delay (no t=0 race).
            let period = std::time::Duration::from_secs(30);
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        me.tick().await;
                    }
                }
            }
        });
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(tx) = self.tick_stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        let handles: Vec<Arc<BuiltinHandle>> = self.builtins.lock().unwrap().drain().map(|(_, h)| h).collect();
        for h in handles {
            h.stop();
        }
        self.pending_connect_notifies.lock().unwrap().clear();
        self.clear_mcp_tools_cache();
        self.abort_all_active_streams("Engine shutting down");
        self.auth_sessions.cancel_all();
        self.ycp.stop_all();
    }

    pub(super) fn start_all_builtins(&self) {
        for inst in self.store.builtin_instances().unwrap_or_default() {
            if inst.enabled {
                let _ = self.start_builtin_instance(&inst.id, &inst.connector_id, inst.config);
            }
        }
    }

    pub(super) fn start_builtin_instance(&self, id: &str, connector_id: &str, config: Value) -> Result<()> {
        self.stop_builtin_instance(id);
        let me = self.arc();
        let emit = Arc::new(move |iid: String, ev: InboxEvent| {
            let e = me.clone();
            tokio::spawn(async move {
                e.ingest_builtin(&iid, ev).await;
            });
        });
        let handle = builtin::start_builtin(id.to_string(), connector_id, config, emit)?;
        self.builtins.lock().unwrap().insert(id.to_string(), Arc::new(handle));
        Ok(())
    }

    pub(super) fn stop_builtin_instance(&self, id: &str) {
        if let Some(h) = self.builtins.lock().unwrap().remove(id) {
            h.stop();
        }
    }

    pub(super) fn start_all_managed_externals(&self) {
        for ext in self.store.external_connectors().unwrap_or_default() {
            if ext.enabled && ext.mode == "managed" && !ext.command.is_empty() {
                let raw_tok = self.store.kv_get("_managed_tokens", &ext.id).ok().flatten();
                self.ycp.start_managed(self.arc(), ext, raw_tok);
            }
        }
    }

    /// Compute allowlisted media roots and safe `<data_dir>` subroots for a Bot and connector.
    pub(super) fn allowed_media_roots_for_bot(
        &self,
        c: &BotConfig,
        connector_id: &str,
        restrict_to_turn_workspaces: bool,
    ) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
        let data_dir = self.backend.data_dir();
        let conn_cfg = self
            .store
            .external_connector(connector_id)
            .ok()
            .map(|r| r.config);
        let turn_ws = if restrict_to_turn_workspaces {
            self.bots
                .lock()
                .unwrap()
                .get(&c.id)
                .map(|rt| rt.turn_workspaces.clone())
        } else {
            None
        };
        let active_scratch_dirs: Vec<std::path::PathBuf> = self
            .store
            .active_tasks()
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t.bot_id == c.id && t.mode() == "scratch" && !t.cwd.trim().is_empty())
            .map(|t| std::path::PathBuf::from(t.cwd))
            .collect();
        let subroots = media_guard::allowed_data_dir_subroots(
            &data_dir,
            &c.id,
            connector_id,
            &active_scratch_dirs,
        );
        let roots = media_guard::compute_allowed_roots(
            &data_dir,
            c,
            connector_id,
            conn_cfg.as_ref(),
            turn_ws.as_ref(),
            &active_scratch_dirs,
        );
        (roots, subroots)
    }

    /// Build `BindingView` array for an external connector (sent in `initialize` and `notifications/bindings/updated`).
    /// Injects read-only `_allowedMediaRoots` and `_ownerIds` metadata without mutating persisted `binding.meta`.
    pub fn ycp_bindings_view(&self, connector_id: &str) -> Vec<BindingView> {
        let bots: HashMap<String, BotConfig> = self
            .store
            .bots()
            .unwrap_or_default()
            .into_iter()
            .map(|b| (b.config.id.clone(), b.config))
            .collect();
        self.store
            .bindings_for_connector(connector_id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|b| {
                let cfg = bots.get(&b.bot_id)?;
                let mut meta_obj = match b.meta {
                    Value::Object(m) => m,
                    _ => serde_json::Map::new(),
                };
                let (roots, _) = self.allowed_media_roots_for_bot(cfg, connector_id, false);
                let root_strs: Vec<String> = roots.iter().map(|p| p.display().to_string()).collect();
                let mut owner_ids: Vec<String> = Vec::new();
                for o in &cfg.owners {
                    if o.connector_id == connector_id {
                        for oid in &o.ids {
                            let t = oid.trim();
                            if !t.is_empty() && !owner_ids.iter().any(|x| x == t) {
                                owner_ids.push(t.to_string());
                            }
                        }
                    }
                }
                meta_obj.insert("_allowedMediaRoots".into(), json!(root_strs));
                meta_obj.insert("_ownerIds".into(), json!(owner_ids));
                Some(BindingView {
                    binding_id: b.id,
                    bot_id: b.bot_id,
                    bot_name: cfg.name.clone(),
                    enabled: b.enabled && cfg.enabled,
                    scopes: b.scopes,
                    meta: Value::Object(meta_obj),
                })
            })
            .collect()
    }

    /// Push binding metadata updates to every external connector bound to `bot_id`.
    pub(super) fn push_bot_bindings_updated(&self, bot_id: &str) {
        for b in self.store.bindings_for_bot(bot_id).unwrap_or_default() {
            self.push_bindings_updated(&b.connector_id);
        }
    }

    /// Notify an online connector whenever its bindings changed.
    pub(super) fn push_bindings_updated(&self, connector_id: &str) {
        if let Some(live) = self.ycp.live_of(connector_id) {
            let bindings = self.ycp_bindings_view(connector_id);
            let _ = live.notify("notifications/bindings/updated", json!({ "bindings": bindings }));
        }
    }

    pub(super) fn connector_summaries(&self, c: &BotConfig) -> Vec<ConnectorSummary> {
        self.connector_summaries_for(c, false)
    }

    pub(super) fn connector_summaries_for(&self, c: &BotConfig, is_task: bool) -> Vec<ConnectorSummary> {
        let mut out = vec![];
        let mut seen = HashSet::new();
        let builtins = self.store.builtin_instances().unwrap_or_default();
        let externals = self.store.external_connectors().unwrap_or_default();
        let bindings = self.store.bindings_for_bot(&c.id).unwrap_or_default();

        // Bound external connectors first
        for b in bindings {
            if !b.enabled || !seen.insert(b.connector_id.clone()) {
                continue;
            }
            let Some(ext) = externals.iter().find(|e| e.id == b.connector_id) else { continue };
            let live = if ext.enabled { self.ycp.live_of(&ext.id) } else { None };
            let has_mcp_scope = b.scopes.iter().any(|s| s == "mcp:expose");
            let status = if !ext.enabled {
                "disabled"
            } else if live.is_some() {
                "online"
            } else if ext.mode == "managed" && self.ycp.is_managed_running(&ext.id) {
                "starting"
            } else {
                "offline"
            };
            let mut mcp_servers: Vec<McpServerSummary> = if has_mcp_scope {
                live.as_ref()
                    .map(|l| {
                        l.mcp_servers_snapshot()
                            .into_iter()
                            .filter(|s| s.allows_role(is_task))
                            .map(|s| McpServerSummary {
                                name: s.name,
                                description: helpers::truncate(s.description.trim(), 160),
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            };
            mcp_servers.sort_by(|a, b| a.name.cmp(&b.name));
            // Read local manifest.json at most once (only when offline/disabled/starting or lacking MCP server descriptions).
            let manifest_meta = if live.is_none() || mcp_servers.is_empty() {
                read_manifest_meta(&ext.manifest_dir)
            } else {
                None
            };
            let mut caps = live
                .as_ref()
                .map(|l| l.capabilities.clone())
                .unwrap_or_else(|| {
                    manifest_meta
                        .as_ref()
                        .map(|m| m.capabilities.clone())
                        .unwrap_or_default()
                });
            caps.sort();
            caps.dedup();
            let (health_state, health_detail) = live
                .as_ref()
                .map(|l| {
                    let hs = l.health_state.lock().unwrap().trim().to_string();
                    let hd = l.health_detail.lock().unwrap().trim().to_string();
                    if hs.is_empty() || hs == "ok" {
                        (None, None)
                    } else {
                        (Some(hs), (!hd.is_empty()).then(|| helpers::truncate(&hd, 160)))
                    }
                })
                .unwrap_or((None, None));
            let description = if mcp_servers.is_empty() {
                manifest_meta.and_then(|m| m.description)
            } else {
                None
            };
            let has_guide = live.as_ref().and_then(|l| l.prompt_hint.as_ref()).is_some();
            out.push(ConnectorSummary {
                id: ext.id.clone(),
                name: ext.name.clone(),
                kind: format!("external:{}", ext.mode),
                status: status.into(),
                capabilities: caps,
                mcp_servers,
                has_guide,
                has_binding: true,
                has_mcp_scope,
                health_state,
                health_detail,
                description,
            });
        }

        // Configured triggers & notify targets (built-ins + any referenced external)
        for id in c.triggers.iter().chain(c.notify.iter()) {
            if id == APP_INSTANCE || !seen.insert(id.clone()) {
                continue;
            }
            if let Some(bi) = builtins.iter().find(|i| &i.id == id) {
                out.push(ConnectorSummary {
                    id: bi.id.clone(),
                    name: bi.name.clone(),
                    kind: format!("builtin:{}", bi.connector_id),
                    status: if bi.enabled { "online" } else { "disabled" }.into(),
                    capabilities: vec!["inbox".into()],
                    mcp_servers: vec![],
                    has_guide: true,
                    has_binding: false,
                    has_mcp_scope: false,
                    health_state: None,
                    health_detail: None,
                    description: None,
                });
            } else if let Some(ext) = externals.iter().find(|e| &e.id == id) {
                let live = if ext.enabled { self.ycp.live_of(&ext.id) } else { None };
                let status = if !ext.enabled {
                    "disabled"
                } else if live.is_some() {
                    "online"
                } else if ext.mode == "managed" && self.ycp.is_managed_running(&ext.id) {
                    "starting"
                } else {
                    "offline"
                };
                let manifest_meta = read_manifest_meta(&ext.manifest_dir);
                let mut caps = live
                    .as_ref()
                    .map(|l| l.capabilities.clone())
                    .unwrap_or_else(|| {
                        manifest_meta
                            .as_ref()
                            .map(|m| m.capabilities.clone())
                            .unwrap_or_default()
                    });
                caps.sort();
                caps.dedup();
                let has_guide = live.as_ref().and_then(|l| l.prompt_hint.as_ref()).is_some();
                out.push(ConnectorSummary {
                    id: ext.id.clone(),
                    name: ext.name.clone(),
                    kind: format!("external:{}", ext.mode),
                    status: status.into(),
                    capabilities: caps,
                    mcp_servers: vec![],
                    has_guide,
                    has_binding: false,
                    has_mcp_scope: false,
                    health_state: None,
                    health_detail: None,
                    description: manifest_meta.and_then(|m| m.description),
                });
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub(super) fn connector_guides(&self, c: &BotConfig) -> Vec<ConnectorGuide> {
        let mut out = vec![];
        let mut seen = HashSet::new();
        let builtins = self.store.builtin_instances().unwrap_or_default();
        let specs = builtin::specs();
        for b in self.store.bindings_for_bot(&c.id).unwrap_or_default() {
            if !seen.insert(b.connector_id.clone()) {
                continue;
            }
            if let Ok(ext) = self.store.external_connector(&b.connector_id) {
                let live = self.ycp.live_of(&ext.id);
                out.push(ConnectorGuide {
                    id: ext.id,
                    name: ext.name,
                    capabilities: live.as_ref().map(|l| l.capabilities.clone()).unwrap_or_default(),
                    prompt_hint: live.and_then(|l| l.prompt_hint.clone()),
                });
            }
        }
        for id in &c.triggers {
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(bi) = builtins.iter().find(|i| &i.id == id) {
                let prompt_hint = specs.iter().find(|s| s.id == bi.connector_id).and_then(|s| s.prompt.clone());
                out.push(ConnectorGuide {
                    id: bi.id.clone(),
                    name: bi.name.clone(),
                    capabilities: vec!["inbox".into()],
                    prompt_hint,
                });
            }
        }
        out
    }

    pub(super) fn bot_prompt(&self, c: &BotConfig) -> String {
        prompt::bot_prompt(c)
    }

    pub(super) fn link(&self, c: &BotConfig, role: &str, task_id: Option<&str>) -> Value {
        json!({
            "botId": c.id,
            "botName": c.name,
            "role": role,
            "taskId": task_id,
        })
    }

    pub(super) fn spawn_ensure(&self, bot_id: &str) {
        let me = self.arc();
        let id = bot_id.to_string();
        tokio::spawn(async move {
            let _ = me.ensure_session(&id).await;
        });
    }

    /// Ensure the Bot's persistent orchestration session exists and has its latest system prompt.
    pub async fn ensure_session(&self, bot_id: &str) -> Result<SessionRef> {
        let lock = self
            .session_locks
            .lock()
            .unwrap()
            .entry(bot_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            rt.starting = true;
        }
        let res = self.ensure_session_inner(bot_id).await;
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            rt.starting = false;
            match &res {
                Ok(_) => rt.error = None,
                Err(e) => rt.error = Some(format!("{e:#}")),
            }
        }
        self.changed();
        if res.is_ok() {
            self.deliver(bot_id).await;
        }
        res
    }

    async fn ensure_session_inner(&self, bot_id: &str) -> Result<SessionRef> {
        let row = self.store.bot(bot_id)?;
        let c = &row.config;
        let legacy = self.store.memories(bot_id, None).unwrap_or_default();
        {
            let lock = crate::memory_files::bot_memory_lock(bot_id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok((soul, mem)) =
                crate::memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), c, &legacy)
            {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                if rt.soul_baseline.is_none() {
                    rt.soul_baseline = Some(soul);
                }
                if rt.memory_baseline.is_none() {
                    rt.memory_baseline = Some(mem);
                }
            }
        }
        let allowed = self.backend.mcp_supported_agents();
        if !crate::config::is_valid_bot_agent_for(c.bot.tool.trim(), Some(&allowed)) {
            return Err(AppError::coded(
                error_codes::UNSUPPORTED,
                "bots.toolUnsupported",
                format!("Bots can only use AI agents that support MCP: {}", c.bot.tool),
            )
            .param("tool", c.bot.tool.as_str())
            .param("agent", c.bot.tool.as_str())
            .into());
        }
        let prompt = self.bot_prompt(c);
        if let Some(existing) = row.session.clone() {
            let updated = self
                .rpc(
                    "session.setSystemPrompt",
                    json!({ "sessionId": existing.session_id, "prompt": prompt }),
                )
                .await;
            match updated {
                Ok(info) => {
                    let tool_matches = session_agent_id(&info)
                        .as_deref()
                        .map_or(true, |a| a == c.bot.tool.trim());
                    if tool_matches {
                        let _ = self
                            .rpc(
                                "session.setBot",
                                json!({ "sessionId": existing.session_id, "bot": self.link(c, "bot", None) }),
                            )
                            .await;
                        if info["title"].as_str().is_some_and(|t| t != c.name) {
                            let _ = self
                                .rpc(
                                    "session.rename",
                                    json!({ "sessionId": existing.session_id, "title": c.name }),
                                )
                                .await;
                        }
                        let mut bots = self.bots.lock().unwrap();
                        let rt = bots.entry(bot_id.into()).or_default();
                        rt.status = info["status"].as_str().map(str::to_string);
                        rt.context = info["contextPercent"].as_f64();
                        return Ok(existing);
                    }
                    // The Bot's configured AI tool changed: retire the previous tool's session and recreate below.
                    let _ = self
                        .rpc("session.delete", json!({ "sessionId": existing.session_id }))
                        .await;
                    let _ = self.store.set_bot_session(bot_id, None);
                }
                Err(e) if helpers::is_session_not_found(&e) => {
                    let _ = self.store.set_bot_session(bot_id, None);
                }
                Err(e) => return Err(e),
            }
        }
        let cwd = if c.bot.cwd.trim().is_empty() {
            crate::memory_files::bot_home_dir(&self.backend.data_dir(), c)
                .display()
                .to_string()
        } else {
            c.bot.cwd.clone()
        };
        let _ = self.rpc("fs.mkdir", json!({ "path": cwd })).await;
        let mut create_params = json!({
            "cwd": cwd,
            "title": c.name,
            "model": c.bot.model,
            "effort": c.bot.effort,
            "permissionMode": c.bot.permission_mode,
            "accountId": c.bot.account_id,
            "appendSystemPrompt": prompt,
            "bot": self.link(c, "bot", None),
        });
        apply_session_create_agent(&mut create_params, &c.bot.tool);
        let info = self.rpc("session.create", create_params).await?;
        let sid = info["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("session.create returned no id"))?
            .to_string();
        let sref = SessionRef {
            host: "local".into(),
            session_id: sid,
        };
        self.store.set_bot_session(bot_id, Some(sref.clone()))?;
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            rt.status = Some("idle".into());
            rt.notes_due = true;
            rt.memories_due = true;
            rt.sops_due = true;
            rt.soul_sha = None;
            rt.memory_sha = None;
            rt.connectors_sha = None;
        }
        self.clear_sops_synced(bot_id);
        self.clear_connectors_synced(bot_id);
        Ok(sref)
    }

    pub(super) fn connectors_prev_synced_digest(&self, bot_id: &str, sid: &str) -> Option<String> {
        let key = format!("bot:{bot_id}");
        let prev = self
            .store
            .kv_get(&key, "bot_connectors_synced")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())?;
        if prev["sessionId"].as_str() != Some(sid) {
            return None;
        }
        prev["digest"].as_str().map(str::to_string)
    }

    pub(super) fn mark_connectors_synced(&self, bot_id: &str, sid: &str, digest: &str, count: usize) {
        let key = format!("bot:{bot_id}");
        let val = json!({
            "sessionId": sid,
            "digest": digest,
            "count": count,
        });
        let _ = self
            .store
            .kv_set(&key, "bot_connectors_synced", Some(&val.to_string()));
    }

    pub(super) fn clear_connectors_synced(&self, bot_id: &str) {
        let _ = self.store.kv_set(&format!("bot:{bot_id}"), "bot_connectors_synced", None);
    }

    /// Flush any deferred `<connector-connected>` wakeups for `connector_id` once its YCP
    /// `initialize` handshake lands (or on fallback timeout).
    pub(crate) fn flush_connector_connected_notifies(&self, connector_id: &str) {
        let waiters = self
            .pending_connect_notifies
            .lock()
            .unwrap()
            .remove(connector_id)
            .unwrap_or_default();
        for (bot_id, connector_name) in waiters {
            self.notify_bot_connector_connected(&bot_id, connector_id, &connector_name);
        }
    }

    pub(super) fn sops_digest(sops: &[crate::config::Sop]) -> String {
        let raw = serde_json::to_string(sops).unwrap_or_default();
        crate::store::hash_token(&raw)
    }

    pub(super) fn sops_sync_needed(&self, bot_id: &str, sid: &str, sops: &[crate::config::Sop]) -> (bool, bool) {
        let key = format!("bot:{bot_id}");
        let prev = self
            .store
            .kv_get(&key, "bot_sops_synced")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let digest = Self::sops_digest(sops);
        let had_before = prev.as_ref().is_some_and(|v| v["count"].as_u64().unwrap_or(0) > 0);
        if sops.is_empty() {
            return (false, had_before);
        }
        let synced = prev
            .as_ref()
            .is_some_and(|v| v["sessionId"].as_str() == Some(sid) && v["digest"].as_str() == Some(digest.as_str()));
        (!synced, false)
    }

    pub(super) fn mark_sops_synced(&self, bot_id: &str, sid: &str, sops: &[crate::config::Sop]) {
        let key = format!("bot:{bot_id}");
        let val = json!({
            "sessionId": sid,
            "digest": Self::sops_digest(sops),
            "count": sops.len(),
        });
        let _ = self.store.kv_set(&key, "bot_sops_synced", Some(&val.to_string()));
    }

    pub(super) fn clear_sops_synced(&self, bot_id: &str) {
        let _ = self.store.kv_set(&format!("bot:{bot_id}"), "bot_sops_synced", None);
    }

    pub(super) async fn save(&self, c: BotConfig, origin: &str) -> Result<BotConfig> {
        self.save_with(c, origin, true).await
    }

    pub(super) async fn save_with(&self, c: BotConfig, origin: &str, ensure: bool) -> Result<BotConfig> {
        let _guard = self.save_lock.lock().await;
        self.save_locked(c, origin, ensure).await
    }

    pub(super) async fn save_locked(&self, mut c: BotConfig, origin: &str, ensure: bool) -> Result<BotConfig> {
        if c.id.trim().is_empty() {
            c.id = helpers::short_id("bot");
        }
        let id = c.id.clone();
        let now = now_ms();
        let allowed = self.backend.mcp_supported_agents();
        let saved = self.store.save_bot_tx(&id, origin, now, Some(&allowed), |old| {
            let delta = old.and_then(|o| prompt::format_sops_delta(&o.config.sops, &c.sops));
            let inbox_raw = delta.and_then(|(summary, body)| {
                let item = Inbox::note(
                    format!("<sops-updated summary=\"{}\">\n{body}\n</sops-updated>", helpers::attr(&summary)),
                    false,
                    TurnTrust::Owner,
                );
                serde_json::to_string(&item).ok()
            });
            Ok((c, inbox_raw))
        })?;
        // Mirror persisted SOP delta row into in-memory inbox so it is delivered & cleaned up cleanly
        if let Some((db_id, raw)) = saved.inbox_row {
            if let Ok(mut item) = serde_json::from_str::<Inbox>(&raw) {
                item.db_id = Some(db_id);
                self.bots
                    .lock()
                    .unwrap()
                    .entry(saved.config.id.clone())
                    .or_default()
                    .inbox
                    .push(item);
            }
        }
        // Push binding updates to any external connectors bound to this Bot
        for b in self.store.bindings_for_bot(&saved.config.id).unwrap_or_default() {
            self.push_bindings_updated(&b.connector_id);
        }
        let prompt_or_spec_changed = saved.old.as_ref().map_or(true, |o| {
            self.bot_prompt(&o.config) != self.bot_prompt(&saved.config) || o.config.bot != saved.config.bot
        });
        if ensure && saved.config.enabled && (prompt_or_spec_changed || saved.old.as_ref().and_then(|o| o.session.as_ref()).is_none()) {
            let _ = self.ensure_session(&saved.config.id).await;
        }
        self.changed();
        Ok(saved.config)
    }

    pub(super) async fn save_mut_with<F>(&self, id: &str, origin: &str, ensure: bool, f: F) -> Result<BotConfig>
    where
        F: FnOnce(&mut BotConfig) -> Result<()>,
    {
        let _guard = self.save_lock.lock().await;
        let mut c = self.store.bot(id)?.config;
        f(&mut c)?;
        self.save_locked(c, origin, ensure).await
    }

    /// Reset prompt/memory/SOP sync markers for any Bot bound to `session_id` (called by daemon
    /// on explicit `session.clear` or `session.compact` so the next turn re-injects SOUL/memories/SOPs).
    pub fn reset_session_sync(&self, session_id: &str) {
        let Ok(bots_rows) = self.store.bots() else {
            return;
        };
        for b in bots_rows {
            if b.session.as_ref().is_some_and(|s| s.session_id == session_id) {
                {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(b.config.id.clone()).or_default();
                    rt.notes_due = true;
                    rt.memories_due = true;
                    rt.sops_due = true;
                    rt.soul_sha = None;
                    rt.memory_sha = None;
                    rt.connectors_sha = None;
                }
                self.clear_sops_synced(&b.config.id);
                self.clear_connectors_synced(&b.config.id);
            }
        }
    }

    pub(super) async fn delete_bot(&self, id: &str, sessions: bool) -> Result<Vec<String>> {
        let bot = self.store.bot(id)?;
        let _cleaning_guard = self.try_acquire_cleaning_bot(id)?;
        let tasks = self.store.tasks(Some(id), 100_000).unwrap_or_default();
        let bound_connectors: Vec<String> = self
            .store
            .bindings_for_bot(id)
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.connector_id)
            .collect();
        let mut kept = vec![];
        if sessions {
            let mut branch_cache = tasks::RepoBranchCache::default();
            let bot_main_sid = bot.session.as_ref().map(|s| s.session_id.as_str());
            for mut t in tasks {
                let adopted_sid = helpers::adopted_user_session_id(&t).map(str::to_string);
                let cur_is_adopted_user =
                    adopted_sid.is_some() && t.session_id.as_deref() == adopted_sid.as_deref();
                if cur_is_adopted_user {
                    if let Some(sid) = t.session_id.as_deref() {
                        let _ = self.rpc("session.setBot", json!({ "sessionId": sid, "bot": Value::Null })).await;
                    }
                } else {
                    if let Some(sid) = t.session_id.as_deref() {
                        if bot_main_sid != Some(sid) {
                            let _ = self.rpc("session.kill", json!({ "sessionId": sid })).await;
                        }
                    }
                    if helpers::has_bot_created_worktree(&t) {
                        let wt_res = self
                            .drop_worktree_safe(&mut t, true, false, false, Some(&mut branch_cache))
                            .await;
                        if matches!(
                            wt_res.status,
                            tasks::WorktreeCleanupStatus::KeptDirty
                                | tasks::WorktreeCleanupStatus::KeptUnmerged
                                | tasks::WorktreeCleanupStatus::Error
                        ) {
                            if let Some(p) = wt_res.path {
                                kept.push(p);
                            }
                        }
                    }
                    if let Some(sid) = t.session_id.as_deref() {
                        if bot_main_sid != Some(sid) {
                            let _ = self.rpc("session.delete", json!({ "sessionId": sid })).await;
                        }
                    }
                }
                let legacy_priors_cleaned = t.cleaned_at.is_some() && t.session_id.is_none();
                if !legacy_priors_cleaned {
                    if let Some(priors) = t.spec["priorSessions"].as_array() {
                        for p in priors {
                            if p["cleaned"].as_bool() == Some(true) {
                                continue;
                            }
                            if let Some(psid) = p["sessionId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                if adopted_sid.as_deref() == Some(psid) {
                                    // Never kill/delete the user's original adopted session; unbind only.
                                    let _ = self
                                        .rpc("session.setBot", json!({ "sessionId": psid, "bot": Value::Null }))
                                        .await;
                                } else if bot_main_sid != Some(psid) {
                                    let _ = self.rpc("session.delete", json!({ "sessionId": psid })).await;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(s) = bot.session {
                let _ = self.rpc("session.delete", json!({ "sessionId": s.session_id })).await;
            }
        } else {
            // Unlink preserved sessions so startup orphan pruning never deletes them later.
            for t in tasks {
                if let Some(sid) = t.session_id.as_deref() {
                    let _ = self.rpc("session.setBot", json!({ "sessionId": sid, "bot": Value::Null })).await;
                }
                let legacy_priors_cleaned = t.cleaned_at.is_some() && t.session_id.is_none();
                if !legacy_priors_cleaned {
                    if let Some(priors) = t.spec["priorSessions"].as_array() {
                        for p in priors {
                            if p["cleaned"].as_bool() == Some(true) {
                                continue;
                            }
                            if let Some(psid) = p["sessionId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                let _ = self.rpc("session.setBot", json!({ "sessionId": psid, "bot": Value::Null })).await;
                            }
                        }
                    }
                }
            }
            if let Some(s) = bot.session {
                let _ = self
                    .rpc("session.setBot", json!({ "sessionId": s.session_id, "bot": Value::Null }))
                    .await;
            }
        }
        self.store.delete_bot(id)?;
        self.bots.lock().unwrap().remove(id);
        self.session_locks.lock().unwrap().remove(id);
        for cid in bound_connectors {
            self.push_bindings_updated(&cid);
        }
        self.changed();
        Ok(kept)
    }

    pub(super) async fn prune_deleted_bot_sessions(&self) {
        let Ok(bots) = self.store.bots() else { return };
        let valid: HashSet<String> = bots.into_iter().map(|b| b.config.id).collect();
        let Ok(list) = self.rpc("session.list", json!({})).await else { return };
        for s in list.as_array().into_iter().flatten() {
            if let Some(bid) = s["bot"]["botId"].as_str() {
                if !valid.contains(bid) {
                    if let Some(sid) = s["id"].as_str() {
                        let _ = self.rpc("session.delete", json!({ "sessionId": sid })).await;
                    }
                }
            }
        }
    }

    pub(super) fn connector_label(&self, id: &str) -> String {
        if id == APP_INSTANCE {
            return "App".into();
        }
        if let Ok(ext) = self.store.external_connector(id) {
            return format!("{} ({})", ext.name, ext.id);
        }
        if let Ok(list) = self.store.builtin_instances() {
            if let Some(bi) = list.into_iter().find(|i| i.id == id) {
                return format!("{} ({})", bi.name, bi.connector_id);
            }
        }
        id.to_string()
    }
}

pub(super) struct ManifestMeta {
    pub(super) id: String,
    pub(super) group: String,
    pub(super) name: String,
    pub(super) capabilities: Vec<String>,
    pub(super) description: Option<String>,
}

/// Read metadata from a connector's local `manifest.json` (rejecting symlinks and oversized files)
/// so offline/starting connectors remain descriptive and matchable by canonical app id/group.
pub(super) fn read_manifest_meta(manifest_dir: &str) -> Option<ManifestMeta> {
    let dir = manifest_dir.trim();
    if dir.is_empty() {
        return None;
    }
    let path = std::path::Path::new(dir).join("manifest.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let mf = serde_json::from_str::<crate::ycp::protocol::ConnectorManifest>(&raw).ok()?;
    let desc = mf.description.trim();
    let description = (!desc.is_empty()).then(|| helpers::truncate(desc, 180));
    Some(ManifestMeta {
        id: mf.id,
        group: mf.group,
        name: mf.name,
        capabilities: mf.capabilities,
        description,
    })
}

/// Resolve the canonical AI agent identifier (`"claude"`, `"acp:foo"`, …) from a `SessionInfo` JSON object,
/// preferring v2 `agent` and falling back to legacy `tool` + `acpAgentId`.
pub(super) fn session_agent_id(info: &Value) -> Option<String> {
    if let Some(a) = info["agent"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(a.to_string());
    }
    let tool = info["tool"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    if tool == "acp" {
        if let Some(slug) = info["acpAgentId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("acp:{slug}"));
        }
    }
    Some(tool.to_string())
}

/// Populate `agent`, legacy `tool`, and optional `acpAgentId` on a `session.create` payload.
pub(super) fn apply_session_create_agent(params: &mut Value, raw_agent: &str) {
    let Some(obj) = params.as_object_mut() else {
        return;
    };
    let trimmed = raw_agent.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(aid) = yi_proto::AgentId::try_new(trimmed) {
        let (legacy_tool, slug) = aid.to_legacy_pair();
        obj.insert("agent".into(), json!(aid.as_str()));
        obj.insert("tool".into(), json!(legacy_tool));
        if let Some(slug) = slug {
            obj.insert("acpAgentId".into(), json!(slug));
        }
    } else {
        obj.insert("tool".into(), json!(trimmed));
    }
}
