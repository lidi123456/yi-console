//! The Bot engine: keeps each enabled Bot's session alive, admits connector events, delivers them to the Bot in merged
//! messages, runs the Bot's tools (spawning and steering tasks), relays task reports, and asks people for help.
//!
//! Everything here runs in the desktop app. Hosts only see ordinary sessions with a `BotLink`, an appended system
//! prompt and a client MCP server (`yi_bot` / `yi_task`) whose calls come back here through `clientMcp.call`.

mod approvals;
mod commands;
mod config_changes;
mod helpers;
mod inbox;
mod tasks;
mod tick;
mod tools;
#[cfg(test)]
mod tests;

pub use helpers::now_ms;

use crate::config::BotConfig;
use crate::connectors::builtin::{self, Builtin, APP_INSTANCE};
use crate::connectors::wasm::Wasm;
use crate::connectors::{package, ConnectorHost, ConnectorInstance, ConnectorRuntime, Manifest, TriggerEvent};
use crate::prompt;
use crate::store::{Instance, SessionRef, Store};
use crate::tools::BOT_SERVER;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use yi_client::{ClientHub, Identity};
use yi_proto::{error_codes, AppError};

/// kv namespace of the app's own connector settings
pub(super) const APP_KV: &str = "_app";
/// Attempts before an outgoing message is given up
pub(super) const OUTBOX_ATTEMPTS: u32 = 8;
/// Drafts the owner doesn't decide on within this many hours are dropped
pub(super) const APPROVAL_HOURS: i64 = 2;
/// A routine run still open after this long is closed as failed
pub(super) const RUN_HOURS: i64 = 6;
/// Maximum silent SOP pre-review rejections before letting a task reach `ready` for the owner
pub(super) const MAX_SOP_REVIEWS: u32 = 2;
/// `UserMessage.origin` of what the engine sends to Bot and task sessions: the app shows it as a system note
pub(super) const ENGINE_ORIGIN: &str = "bot-engine";
/// Characters of a task's text that go into a report card; the rest is read with task_status
pub(super) const REPORT_CHARS: usize = 600;

/// Code-enforced trust level for the Bot's current turn (guards `update_config` and `memory_save` / `memory_delete`)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(super) enum TurnTrust {
    /// Any external trigger event or scheduled routine in this turn (cannot write memories or config)
    External = 0,
    /// Only task reports (may save workspace-scoped memories for the reporting task's workspace only)
    TaskReport = 1,
    /// Owner edited/approved a draft or answered a decision card (may save global & workspace memories)
    Review = 2,
    /// Owner directly spoke in the Bot session (highest trust: unlocks `update_config` and `request_secret`)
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

/// Something waiting to be told to a Bot
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Inbox {
    pub(super) text: String,
    /// Trigger events this item delivers (an event card)
    #[serde(default)]
    pub(super) events: Vec<String>,
    /// false: a follow-up note that rides along with the next message instead of waking the Bot
    pub(super) wake: bool,
    /// The owner's own words (the first message of a new Bot): the turn counts as the owner's
    #[serde(default)]
    pub(super) owner: bool,
    /// Code-enforced trust level of this item
    #[serde(default)]
    pub(super) trust: TurnTrust,
    /// Canonical workspace keys (`<host>:<cwd>`) touched by task reports in this item
    #[serde(default)]
    pub(super) workspaces: Vec<String>,
    /// Tasks entering `reviewing` in this item (auto-promoted to `ready` if the Bot finishes the turn without acting)
    #[serde(default)]
    pub(super) reviewing: Vec<String>,
    /// The routine run this item starts
    #[serde(default)]
    pub(super) run: Option<String>,
    /// Row id in `bot_inbox` while waiting to be delivered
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
            db_id: None,
        }
    }
}

/// A configuration change the Bot asked for that needs the owner's confirmation in the app
#[derive(Clone)]
pub(super) struct PendingChange {
    pub(super) id: String,
    pub(super) config: BotConfig,
    pub(super) instances: Vec<Value>,
    pub(super) summary: String,
    /// What makes it sensitive: "accept", "allow", "permission"
    pub(super) items: Vec<String>,
}

/// The Bot asked the owner to enter (or replace) secrets of a connector instance it uses
#[derive(Clone)]
pub(super) struct SecretRequest {
    pub(super) id: String,
    pub(super) instance_id: String,
    pub(super) fields: Vec<String>,
    pub(super) reason: String,
}

#[derive(Default)]
pub(super) struct BotRt {
    /// The Bot session's status as last seen (idle / running / exited …); None until known
    pub(super) status: Option<String>,
    pub(super) context: Option<f64>,
    pub(super) inbox: Vec<Inbox>,
    /// ensure_session is running
    pub(super) starting: bool,
    /// A message is being sent
    pub(super) sending: bool,
    /// Why the session could not be started or reached
    pub(super) error: Option<String>,
    /// Attach the notes to the next message (new session or after compaction)
    pub(super) notes_due: bool,
    /// Attach durable memories to the next message (new session or after compaction; keeps `bot_prompt` static)
    pub(super) memories_due: bool,
    /// Attach L0 SOP directory to the next message (new session or after compaction; keeps `bot_prompt` static)
    pub(super) sops_due: bool,
    pub(super) compacting: bool,
    /// Trigger events delivered in the current turn: a spawn_task without event ids during that turn is about them
    pub(super) turn_events: Vec<String>,
    /// Trust level of the current turn (defaults to Owner while idle so direct owner typing runs as Owner)
    pub(super) turn_trust: TurnTrust,
    /// Canonical workspace keys of tasks whose reports started the current turn
    pub(super) turn_workspaces: HashSet<String>,
    /// Tasks delivered in `reviewing` state in the current turn (auto-promoted to `ready` when turn ends untouched)
    pub(super) turn_reviewing: Vec<String>,
    pub(super) pending: Option<PendingChange>,
    /// Secrets the Bot asked the owner for with request_secret (memory only); missing required secrets of the
    /// instances it uses need no request, their cards are worked out from the configuration
    pub(super) secret_requests: Vec<SecretRequest>,
    /// Routine runs delivered in the current turn: closed as done when it ends without routine_done
    pub(super) turn_runs: Vec<String>,
    /// Next scheduled run per routine id, with the schedule it was computed from
    pub(super) routine_due: HashMap<String, (String, i64)>,
}

pub struct Engine {
    pub(super) me: Weak<Engine>,
    pub(super) hub: Weak<ClientHub>,
    pub store: Store,
    pub(super) identity: Identity,
    /// The tokio runtime the engine was created in (connector threads hop onto it)
    pub(super) rt: tokio::runtime::Handle,
    pub(super) runtimes: Vec<Arc<dyn ConnectorRuntime>>,
    /// Installed WASM plugins; None when the runtime could not start
    pub(super) wasm: Option<Arc<Wasm>>,
    /// Packages read by `connectors.inspect`, waiting for the person to confirm
    pub(super) staged: Mutex<HashMap<String, package::Staged>>,
    pub(super) instances: Mutex<HashMap<String, Arc<dyn ConnectorInstance>>>,
    pub(super) health: Mutex<HashMap<String, Value>>,
    pub(super) bots: Mutex<HashMap<String, BotRt>>,
    /// Tasks whose host connection came back: offline calls are being caught up
    pub(super) catching_up: Mutex<HashSet<String>>,
    /// Queued tasks currently inside start_task so concurrent callers cannot double-spawn
    pub(super) starting_tasks: Mutex<HashSet<String>>,
    /// Per-connector async lock serializing install/uninstall/setEnabled against concurrent requests.
    pub(super) connector_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Serializes transactional Bot saves/toggles/restores so DB versions and `<sops-updated>` enqueue order match.
    pub(super) save_lock: tokio::sync::Mutex<()>,
    /// Last client_mcp payload digest synced per `(task_id, session_id)` so pre-upgrade or stale sessions migrate cleanly.
    pub(super) synced_task_mcp: Mutex<HashMap<(String, String), String>>,
    /// Whether each task session was last seen busy (a turn, background work or queued messages); a busy session
    /// that settles while its task is still working ended its turn without a report
    pub(super) task_busy: Mutex<HashMap<String, bool>>,
    #[cfg(test)]
    pub(super) rpc_mock: Mutex<Option<Arc<dyn Fn(&str, &str, Value) -> Result<Value> + Send + Sync>>>,
}

/// A connector instance's view of the engine. WASM instances call it from their own threads, outside the tokio
/// runtime: anything async goes through `rt`
struct InstanceHost {
    engine: Weak<Engine>,
    id: String,
    config: Value,
    rt: tokio::runtime::Handle,
}

impl ConnectorHost for InstanceHost {
    fn instance_id(&self) -> &str {
        &self.id
    }
    fn config(&self) -> Value {
        self.config.clone()
    }
    fn emit(&self, event: TriggerEvent) {
        if let Some(e) = self.engine.upgrade() {
            let (follow_ups, to_deliver, any_changed) = e.ingest_sync(&self.id, event);
            self.rt.spawn(async move {
                e.finish_ingest(follow_ups, to_deliver, any_changed).await;
            });
        }
    }
    fn kv_get(&self, key: &str) -> Option<String> {
        self.engine.upgrade()?.store.kv_get(&self.id, key).ok().flatten()
    }
    fn kv_set(&self, key: &str, value: Option<&str>) {
        if let Some(e) = self.engine.upgrade() {
            let _ = e.store.kv_set(&self.id, key, value);
        }
    }
    fn log(&self, level: &str, message: &str) {
        eprintln!("[connector {}] {level}: {message}", self.id);
    }
    fn health(&self, state: &str, detail: &str) {
        if let Some(e) = self.engine.upgrade() {
            let v = json!({"state": state, "detail": detail, "at": now_ms()});
            let same = e.health.lock().unwrap().get(&self.id).is_some_and(|o| o["state"] == v["state"] && o["detail"] == v["detail"]);
            e.health.lock().unwrap().insert(self.id.clone(), v);
            // Polling connectors report ok on every round: only announce real changes
            if !same {
                self.rt.spawn(async move { e.changed() });
            }
        }
    }
}

impl Engine {
    /// `connectors_dir`: where WASM connectors are installed (None: built-in connectors only); `bundled`: WASM connectors shipped
    /// with the app
    pub fn new(hub: &Arc<ClientHub>, store: Store, identity: Identity, connectors_dir: Option<&Path>, bundled: Option<&Path>) -> Arc<Engine> {
        let wasm = connectors_dir.and_then(|d| match Wasm::new(d, bundled) {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!("WASM connector runtime: {e:#}");
                None
            }
        });
        Arc::new_cyclic(|me: &Weak<Engine>| {
            let sink_hub = Arc::downgrade(hub);
            let app_notify: builtin::AppNotify = Arc::new(move |title: &str, body: &str| {
                if let Some(h) = sink_hub.upgrade() {
                    h.emit_event(json!({"type": "bots.notify", "title": title, "body": body}));
                }
            });
            Engine {
                me: me.clone(),
                hub: Arc::downgrade(hub),
                store,
                identity,
                rt: tokio::runtime::Handle::current(),
                runtimes: {
                    let mut r: Vec<Arc<dyn ConnectorRuntime>> = vec![Arc::new(Builtin { app_notify })];
                    if let Some(w) = &wasm {
                        r.push(w.clone());
                    }
                    r
                },
                wasm,
                staged: Mutex::new(HashMap::new()),
                instances: Mutex::new(HashMap::new()),
                health: Mutex::new(HashMap::new()),
                bots: Mutex::new(HashMap::new()),
                catching_up: Mutex::new(HashSet::new()),
                starting_tasks: Mutex::new(HashSet::new()),
                connector_locks: Mutex::new(HashMap::new()),
                save_lock: tokio::sync::Mutex::new(()),
                synced_task_mcp: Mutex::new(HashMap::new()),
                task_busy: Mutex::new(HashMap::new()),
                #[cfg(test)]
                rpc_mock: Mutex::new(None),
            }
        })
    }

    #[cfg(test)]
    pub(super) fn for_tests(store: Store) -> Arc<Engine> {
        Self::for_tests_with_wasm(store, None)
    }

    #[cfg(test)]
    pub(super) fn for_tests_with_wasm(store: Store, wasm: Option<Arc<Wasm>>) -> Arc<Engine> {
        Arc::new_cyclic(|me| Engine {
            me: me.clone(),
            hub: Weak::new(),
            store,
            identity: Identity { client_id: "test".into(), kind: "desktop".into(), name: "test".into() },
            rt: tokio::runtime::Handle::current(),
            runtimes: {
                let mut r: Vec<Arc<dyn ConnectorRuntime>> = vec![];
                if let Some(w) = &wasm {
                    r.push(w.clone());
                }
                r
            },
            wasm,
            staged: Mutex::new(HashMap::new()),
            instances: Mutex::new(HashMap::new()),
            health: Mutex::new(HashMap::new()),
            bots: Mutex::new(HashMap::new()),
            catching_up: Mutex::new(HashSet::new()),
            starting_tasks: Mutex::new(HashSet::new()),
            connector_locks: Mutex::new(HashMap::new()),
            save_lock: tokio::sync::Mutex::new(()),
            synced_task_mcp: Mutex::new(HashMap::new()),
            task_busy: Mutex::new(HashMap::new()),
            rpc_mock: Mutex::new(None),
        })
    }

    pub(super) async fn lock_connector(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.connector_locks.lock().unwrap();
            map.entry(id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    pub(super) fn arc(&self) -> Arc<Engine> {
        self.me.upgrade().expect("engine alive")
    }

    pub(super) fn hub(&self) -> Result<Arc<ClientHub>> {
        self.hub.upgrade().ok_or_else(|| {
            anyhow::Error::from(AppError::coded(
                error_codes::DISCONNECTED,
                "bots.appExiting",
                "App is shutting down",
            ))
        })
    }

    pub fn identity(&self) -> Identity {
        self.identity.clone()
    }

    pub fn client_id(&self) -> &str {
        &self.identity.client_id
    }

    /// Tell the frontend to refetch
    pub(super) fn changed(&self) {
        if let Ok(h) = self.hub() {
            h.emit_event(json!({"type": "bots.changed"}));
        }
    }

    /// Call a host, connecting first if needed
    pub(super) async fn rpc(&self, host: &str, method: &str, params: Value) -> Result<Value> {
        #[cfg(test)]
        if let Some(mock) = self.rpc_mock.lock().unwrap().clone() {
            return mock(host, method, params);
        }
        let hub = self.hub()?;
        if !hub.connected(host) {
            hub.call("hosts.connect", json!({"id": host})).await?;
        }
        hub.host_rpc(host, method, params).await
    }

    pub fn manifests(&self) -> Vec<Manifest> {
        self.runtimes.iter().flat_map(|r| r.manifests()).collect()
    }

    pub(super) fn manifest(&self, connector_id: &str) -> Option<Manifest> {
        self.manifests().into_iter().find(|m| m.id == connector_id)
    }

    // ---------- startup ----------

    /// Start connector instances and the enabled Bots
    pub fn start(&self) {
        for i in self.store.instances().unwrap_or_default() {
            if i.enabled {
                self.start_instance(&i);
            }
        }
        // The app notification always exists
        let app = Instance {
            id: APP_INSTANCE.into(),
            connector_id: builtin::APP_NOTIFY.into(),
            name: "App".into(),
            config: json!({}),
            enabled: true,
        };
        self.start_instance(&app);
        for mut r in self.store.open_runs().unwrap_or_default() {
            r.state = "failed".into();
            r.summary = "Interrupted: the app was closed".into();
            r.ended_at = Some(now_ms());
            let _ = self.store.save_run(&r);
        }
        self.load_persisted_inbox();
        for b in self.store.bots().unwrap_or_default() {
            if b.config.enabled {
                let me = self.arc();
                tokio::spawn(async move {
                    let _ = me.ensure_session(&b.config.id).await;
                });
            }
        }
        // Clean up any sessions of deleted Bots on hosts that are already connected at launch
        {
            let me = self.arc();
            tokio::spawn(async move {
                if let Ok(hub) = me.hub() {
                    if let Ok(v) = hub.call("hosts.list", json!({})).await {
                        for entry in v["hosts"].as_array().into_iter().flatten() {
                            if entry["status"]["status"] == "connected" {
                                if let Some(hid) = entry["config"]["id"].as_str() {
                                    me.prune_deleted_bot_sessions(hid).await;
                                }
                            }
                        }
                    }
                }
            });
        }
        // Housekeeping: timeouts, queued tasks, retries
        let weak = self.me.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let Some(e) = weak.upgrade() else { return };
                e.tick().await;
            }
        });
    }

    /// Plugins switched off as a whole (their instances don't run)
    pub(super) fn disabled_plugins(&self) -> Vec<String> {
        self.store.kv_get(APP_KV, "disabledPlugins").ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub(super) fn start_instance(&self, i: &Instance) {
        self.stop_instance(&i.id);
        if self.disabled_plugins().contains(&i.connector_id) {
            return;
        }
        let Some(m) = self.manifest(&i.connector_id) else {
            self.health.lock().unwrap().insert(i.id.clone(), json!({"state": "error", "detail": "Connector not found"}));
            return;
        };
        let Some(rt) = self.runtimes.iter().find(|r| r.kind() == m.runtime).cloned() else { return };
        let host = Arc::new(InstanceHost { engine: self.me.clone(), id: i.id.clone(), config: i.config.clone(), rt: self.rt.clone() });
        match rt.start(&i.connector_id, host) {
            Ok(inst) => {
                self.instances.lock().unwrap().insert(i.id.clone(), inst);
            }
            Err(e) => {
                self.health.lock().unwrap().insert(i.id.clone(), json!({"state": "error", "detail": format!("{e:#}"), "at": now_ms()}));
            }
        }
    }

    pub(super) fn stop_instance(&self, id: &str) {
        if let Some(old) = self.instances.lock().unwrap().remove(id) {
            old.stop();
        }
        self.health.lock().unwrap().remove(id);
    }

    pub(super) fn instance(&self, id: &str) -> Option<Arc<dyn ConnectorInstance>> {
        self.instances.lock().unwrap().get(id).cloned()
    }

    // ---------- the Bot session ----------

    pub(super) fn link(&self, c: &BotConfig, role: &str, task_id: Option<&str>) -> Value {
        json!({"botId": c.id, "botName": c.name, "role": role, "taskId": task_id, "clientId": self.identity.client_id})
    }

    pub(super) fn bot_prompt(&self, c: &BotConfig) -> String {
        let instances = self.store.instances().unwrap_or_default();
        let manifests = self.manifests();
        let notes = |connector: &str| {
            let m = manifests.iter().find(|m| m.id == connector)?;
            let mut caps = Vec::new();
            if m.has("trigger") {
                caps.push("trigger");
            }
            if m.has("reply") {
                caps.push("reply");
            }
            if m.has("tools") {
                caps.push("tools");
            }
            if m.has("notify") {
                caps.push("notify");
            }
            (!caps.is_empty()).then(|| caps.join(", "))
        };
        let names = self.host_names();
        let host = |id: &str| names.get(id).cloned().unwrap_or_else(|| id.to_string());
        prompt::bot_prompt(c, &instances, &notes, &host)
    }

    pub(super) fn host_names(&self) -> HashMap<String, String> {
        self.hub().map(|h| h.host_names()).unwrap_or_default()
    }

    pub(super) fn sops_sync_needed(&self, bot_id: &str, sid: &str, sops: &[crate::config::Sop]) -> (bool, bool) {
        let desired = prompt::format_sops_for_bot(sops);
        let raw = self.store.kv_get(&format!("bot:{bot_id}"), "bot_sops_synced").ok().flatten();
        let Some(rec) = raw.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()) else {
            return (!desired.is_empty(), false);
        };
        if rec["sessionId"].as_str() != Some(sid) {
            return (!desired.is_empty(), false);
        }
        let prev = rec["digest"].as_str().unwrap_or("");
        if prev == desired {
            (false, false)
        } else if !desired.is_empty() {
            (true, false)
        } else {
            (false, !prev.is_empty())
        }
    }

    pub(super) fn mark_sops_synced(&self, bot_id: &str, sid: &str, sops: &[crate::config::Sop]) {
        let desired = prompt::format_sops_for_bot(sops);
        let v = json!({"sessionId": sid, "digest": desired}).to_string();
        let _ = self.store.kv_set(&format!("bot:{bot_id}"), "bot_sops_synced", Some(&v));
    }

    pub(super) fn clear_sops_synced(&self, bot_id: &str) {
        let _ = self.store.kv_set(&format!("bot:{bot_id}"), "bot_sops_synced", None);
    }

    /// Make sure the Bot has a live session with the current prompt and tools; returns where it is
    pub async fn ensure_session(&self, bot_id: &str) -> Result<SessionRef> {
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            if rt.starting {
                return Err(AppError::coded(
                    error_codes::BUSY,
                    "bots.sessionStarting",
                    "Bot session is already starting",
                )
                .into());
            }
            rt.starting = true;
        }
        let r = self.ensure_session_inner(bot_id).await;
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            rt.starting = false;
            rt.error = r.as_ref().err().map(|e| format!("{e:#}"));
        }
        self.changed();
        if r.is_ok() {
            self.deliver(bot_id).await;
        }
        r
    }

    async fn ensure_session_inner(&self, bot_id: &str) -> Result<SessionRef> {
        let row = self.store.bot(bot_id)?;
        let c = &row.config;
        let mcp = json!([crate::tools::client_mcp(BOT_SERVER, &self.identity.client_id)]);
        let system = self.bot_prompt(c);
        if let Some(s) = row.session.as_ref().filter(|s| s.host == c.bot.host) {
            let p = |extra: Value| {
                let mut v = json!({"sessionId": s.session_id});
                v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                v
            };
            match self.rpc(&s.host, "session.setBot", p(json!({"bot": self.link(c, "bot", None)}))).await {
                Ok(info) => {
                    self.rpc(&s.host, "session.setClientMcp", p(json!({"clientMcp": mcp}))).await?;
                    let info = self.rpc(&s.host, "session.setSystemPrompt", p(json!({"prompt": system}))).await.unwrap_or(info);
                    self.note_status(bot_id, &info);
                    let (need_full_sops, cleared_while_paused) = self.sops_sync_needed(bot_id, &s.session_id, &c.sops);
                    if need_full_sops {
                        self.bots.lock().unwrap().entry(bot_id.into()).or_default().sops_due = true;
                    } else if cleared_while_paused {
                        let already_pending = self
                            .bots
                            .lock()
                            .unwrap()
                            .get(bot_id)
                            .is_some_and(|rt| rt.inbox.iter().any(|i| i.text.starts_with("<sops-updated") && i.text.contains("No SOPs remain configured")));
                        if !already_pending {
                            self.push_trusted(
                                bot_id,
                                "<sops-updated summary=\"cleared\">\nAll previously configured SOPs have been removed. No SOPs remain configured.\n</sops-updated>".into(),
                                false,
                                TurnTrust::Owner,
                            );
                        }
                    }
                    return Ok(s.clone());
                }
                Err(e) if helpers::is_session_not_found(&e) => {}
                Err(e) => return Err(e),
            }
        }
        // A new session
        let cwd = if c.bot.cwd.is_empty() { format!("~/.yi-console/bots/{}", c.id) } else { c.bot.cwd.clone() };
        if c.bot.cwd.is_empty() {
            // Already there is fine
            let _ = self.rpc(&c.bot.host, "fs.mkdir", json!({"path": cwd})).await;
        }
        let info = self
            .rpc(
                &c.bot.host,
                "session.create",
                json!({
                    "tool": c.bot.tool,
                    "cwd": cwd,
                    "title": format!("Bot · {}", c.name),
                    "model": c.bot.model,
                    "effort": c.bot.effort,
                    "permissionMode": c.bot.permission_mode,
                    "accountId": c.bot.account_id,
                    "appendSystemPrompt": system,
                    "clientMcp": mcp,
                    "bot": self.link(c, "bot", None),
                }),
            )
            .await?;
        let sid = info["id"]
            .as_str()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::INTERNAL,
                    "bots.sessionCreateFailed",
                    "Failed to create Bot session",
                )
            })?
            .to_string();
        let s = SessionRef { host: c.bot.host.clone(), session_id: sid };
        self.store.set_bot_session(bot_id, Some(&s))?;
        self.clear_sops_synced(bot_id);
        self.note_status(bot_id, &info);
        if !row.notes.trim().is_empty() {
            self.bots.lock().unwrap().entry(bot_id.into()).or_default().notes_due = true;
        }
        if !self.store.memories(bot_id, None).unwrap_or_default().is_empty() {
            self.bots.lock().unwrap().entry(bot_id.into()).or_default().memories_due = true;
        }
        if !c.sops.is_empty() {
            self.bots.lock().unwrap().entry(bot_id.into()).or_default().sops_due = true;
        }
        Ok(s)
    }

    fn note_status(&self, bot_id: &str, info: &Value) {
        let mut bots = self.bots.lock().unwrap();
        let rt = bots.entry(bot_id.into()).or_default();
        if let Some(s) = info["status"].as_str() {
            rt.status = Some(s.to_string());
        }
        rt.context = info["contextPercent"].as_f64();
    }

    pub(super) fn spawn_ensure(&self, bot_id: &str) {
        let me = self.arc();
        let id = bot_id.to_string();
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> = Box::pin(async move {
            let _ = me.ensure_session(&id).await;
        });
        tokio::spawn(fut);
    }

    /// Connector instances changed: the Bots' generated prompt layer mentions them
    pub(super) async fn refresh_prompts(&self) {
        for b in self.store.bots().unwrap_or_default() {
            if let (true, Some(s)) = (b.config.enabled, &b.session) {
                let _ = self
                    .rpc(&s.host, "session.setSystemPrompt", json!({"sessionId": s.session_id, "prompt": self.bot_prompt(&b.config)}))
                    .await;
            }
        }
    }
}
