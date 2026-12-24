//! One Chrome process: its tabs, out-of-process iframe sessions, dialogs, console buffers and element refs.
//! Tabs are tracked from `Target.targetCreated` and attached with flattened sessions; iframes in other processes are
//! auto-attached per tab via `Target.setAutoAttach { flatten: true }`.

use crate::cdp::{Cdp, Event};
use crate::launch::{self, CdpTransport, LaunchOptions};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

const CONSOLE_LIMIT: usize = 200;
/// Default tab scope for standalone / single-owner `Browser::launch` callers
pub const DEFAULT_SCOPE: &str = "default";
/// Hidden parked tab scope keeping a shared Profile Chrome process warm when all active scopes close
pub const PARKED_SCOPE: &str = "__parked__";
/// Prefix for notes emitted when a page opens a new tab (filtered out when the AI creates a tab itself)
pub(crate) const NEW_TAB_NOTE_PREFIX: &str = "Page opened new tab ";
/// Consistent error substring for refs invalidated by navigation or tab changes
pub(crate) const ERR_STALE_REF: &str = "is stale";
/// Consistent error prefix for JavaScript exceptions thrown while evaluating page scripts
pub(crate) const ERR_PAGE_SCRIPT: &str = "Page script error:";

#[derive(Debug, Clone)]
pub struct Tab {
    /// Short id shown to the model (t1, t2, ...)
    pub id: String,
    /// Owning consumer scope (`DEFAULT_SCOPE`, `PARKED_SCOPE`, or a session/panel lease id)
    pub scope: String,
    pub target_id: String,
    pub session: String,
    pub url: String,
    pub title: String,
    pub main_frame: String,
    /// Lifecycle events seen since the main frame's last navigation (load, DOMContentLoaded, networkIdle, ...)
    pub lifecycle: HashSet<String>,
    /// Main-frame document loads (not same-document URL changes)
    pub navs: u64,
    pub console: VecDeque<String>,
    /// Digest of the last screenshot per scope, for `ifChanged`
    pub shots: HashMap<String, String>,
    /// The iframe browser_frame switched into
    pub frame: Option<FrameSel>,
    /// The last snapshot text and the options it was taken with, for browser_diff
    pub last_snapshot: Option<(String, String)>,
    /// HTTP status of the main document's last load
    pub doc_status: Option<i64>,
    /// Console errors and uncaught exceptions since the main frame's last load
    pub errors: u32,
    /// The renderer crashed; cleared by the next navigation
    pub crashed: bool,
}

#[derive(Debug, Clone)]
pub struct FrameSel {
    pub session: String,
    pub frame: String,
    /// The frame is that session's own root (an out-of-process iframe)
    pub own: bool,
    pub label: String,
}

/// browser_set state, applied to tabs opened later too
#[derive(Debug, Clone, Default)]
pub struct Emulation {
    pub viewport: Option<(u32, u32)>,
    /// Device scale factor, mobile layout and touch (with a viewport)
    pub scale: Option<f64>,
    pub mobile: bool,
    pub touch: bool,
    pub user_agent: Option<String>,
    pub color: Option<String>,
    pub reduced_motion: Option<String>,
    pub offline: bool,
    /// Network throttling: latency ms, download and upload in kbit/s
    pub throttle: Option<(f64, f64, f64)>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub geolocation: Option<(f64, f64, f64)>,
    /// Extra headers on every request
    pub headers: Vec<(String, String)>,
    /// Clear earlier overrides when applying
    pub reset: bool,
    /// The user agent override was removed
    pub reset_ua: bool,
    /// The viewport override was removed (back to the window size) and touch turned off
    pub reset_metrics: bool,
    /// Device preset in force, for the live view's size menu
    pub device: Option<String>,
    /// Live-view zoom factor (0.25..=3.0); None or ~1.0 means 100%
    pub zoom: Option<f64>,
}

impl Emulation {
    pub fn any(&self) -> bool {
        self.viewport.is_some()
            || self.user_agent.is_some()
            || self.color.is_some()
            || self.reduced_motion.is_some()
            || self.offline
            || self.throttle.is_some()
            || self.locale.is_some()
            || self.timezone.is_some()
            || self.geolocation.is_some()
            || !self.headers.is_empty()
            || self.zoom.is_some_and(|z| (z - 1.0).abs() > 0.001)
    }
}

#[derive(Debug, Clone)]
pub struct Dialog {
    pub kind: String,
    pub message: String,
    pub default_prompt: String,
    pub session: String,
}

#[derive(Debug, Clone)]
pub struct RefEntry {
    pub tab: String,
    pub session: String,
    pub frame: String,
    pub backend: i64,
    pub role: String,
    pub name: String,
    /// role + name was unique in the snapshot that made it, so a replaced node may be found again by them
    pub unique: bool,
    pub valid: bool,
}

#[derive(Default)]
pub struct Refs {
    pub map: HashMap<String, RefEntry>,
    pub by_node: HashMap<(String, i64), String>,
    pub next: u32,
    /// Refs of the latest snapshot per tab, in output order (annotated screenshots label these)
    pub latest: HashMap<String, Vec<String>>,
}

impl Refs {
    /// The ref of a DOM node: the same one while the node lives, never a recycled number
    pub fn assign(&mut self, e: RefEntry) -> String {
        let key = (e.session.clone(), e.backend);
        if let Some(r) = self.by_node.get(&key) {
            if let Some(old) = self.map.get_mut(r) {
                if old.valid {
                    old.role = e.role;
                    old.name = e.name;
                    old.unique = e.unique;
                    return r.clone();
                }
            }
        }
        self.next += 1;
        let r = format!("e{}", self.next);
        self.by_node.insert(key, r.clone());
        self.map.insert(r.clone(), e);
        r
    }

    /// Navigation of `frame` in `session` (None: every frame of the session) ends its refs
    pub fn invalidate(&mut self, session: &str, frame: Option<&str>) {
        for e in self.map.values_mut() {
            if e.session == session && frame.is_none_or(|f| e.frame == f) {
                e.valid = false;
            }
        }
        self.by_node.retain(|(s, _), r| !(s == session && self.map.get(r).is_some_and(|e| !e.valid)));
    }

    pub fn invalidate_tab(&mut self, tab: &str) {
        for e in self.map.values_mut().filter(|e| e.tab == tab) {
            e.valid = false;
        }
        let map = &self.map;
        self.by_node.retain(|_, r| map.get(r).is_some_and(|e| e.valid));
    }
}

pub struct ScopeState {
    pub current: Option<String>,
    /// The scope's current tab was closed (by the page or the person): the next call that needs it fails with this
    /// instead of silently acting on another tab
    pub tab_gone: Option<String>,
    /// Things the model should hear about with its next result (auto-accepted alerts, new tabs)
    pub notes: Vec<String>,
    /// A person used the live view since the AI's last call
    pub human: bool,
    /// A tool call is running in this scope
    pub busy: Option<String>,
    /// Where the AI's mouse is, for the live view (screencast frames have no cursor)
    pub pointer: Option<crate::view::Pointer>,
    pub emulation: Emulation,
    pub cast: Option<crate::view::CastConfig>,
    pub frames: watch::Sender<Option<Arc<crate::view::Frame>>>,
    pub routes: Vec<crate::net::Route>,
    /// Headers for requests to one origin only (sent through interception, so they don't leak to other hosts)
    pub scoped_headers: Vec<crate::net::ScopedHeaders>,
    /// HTTP basic auth answers
    pub credentials: Vec<crate::net::Credentials>,
}

impl Default for ScopeState {
    fn default() -> Self {
        Self {
            current: None,
            tab_gone: None,
            notes: Vec::new(),
            human: false,
            busy: None,
            pointer: None,
            emulation: Emulation::default(),
            cast: None,
            frames: watch::channel(None).0,
            routes: Vec::new(),
            scoped_headers: Vec::new(),
            credentials: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct State {
    pub tabs: Vec<Tab>,
    pub scopes: HashMap<String, ScopeState>,
    /// Target id -> scope assigned before `Target.targetCreated` attaches
    pub pending_target_scopes: HashMap<String, String>,
    next_tab: u32,
    attaching: HashSet<String>,
    /// Out-of-process iframe: frame id (= its target id) -> session
    pub oopif: HashMap<String, String>,
    /// Session (tab, iframe, or worker) -> tab target id
    pub session_tab: HashMap<String, String>,
    /// Open confirm/prompt dialogs keyed by tab target id
    pub dialogs: HashMap<String, Dialog>,
    pub refs: Refs,
    pub disconnected: bool,
    /// Default execution context per (session, frame id)
    pub contexts: HashMap<(String, String), i64>,
    /// Request log per tab target
    pub requests: HashMap<String, VecDeque<crate::net::Request>>,
    pub downloads: Vec<crate::net::Download>,
    /// Origins already reported as blocked by the allowlist
    pub blocked: Vec<String>,
    /// Dedicated worker sessions (attached only with an allowlist, for interception)
    pub workers: HashSet<String>,
    /// The data of an intercepted HTML5 drag (Input.dragIntercepted), for browser_drag
    pub drag_data: Option<Value>,
}

impl State {
    pub fn tab(&self, target: &str) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.target_id == target)
    }
    fn tab_mut(&mut self, target: &str) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.target_id == target)
    }
    fn tab_of_session(&mut self, session: &str) -> Option<&mut Tab> {
        let target = self.session_tab.get(session)?.clone();
        self.tab_mut(&target)
    }
    pub fn scope(&self, scope: &str) -> Option<&ScopeState> {
        self.scopes.get(scope)
    }
    pub fn scope_mut(&mut self, scope: &str) -> &mut ScopeState {
        self.scopes.entry(scope.to_string()).or_default()
    }
    pub fn current_tab_in(&self, scope: &str) -> Option<&Tab> {
        self.scopes
            .get(scope)
            .and_then(|s| s.current.as_deref())
            .and_then(|c| self.tab(c))
            .filter(|t| t.scope == scope)
    }
    pub fn dialog_in(&self, scope: &str) -> Option<Dialog> {
        if let Some(cur) = self.current_tab_in(scope) {
            if let Some(d) = self.dialogs.get(&cur.target_id) {
                return Some(d.clone());
            }
        }
        self.tabs
            .iter()
            .filter(|t| t.scope == scope)
            .find_map(|t| self.dialogs.get(&t.target_id).cloned())
    }
    pub fn scope_of_session(&self, session: &str) -> Option<String> {
        let target = self.session_tab.get(session)?;
        self.tab(target)
            .map(|t| t.scope.clone())
            .or_else(|| self.pending_target_scopes.get(target).cloned())
    }
    pub fn push_note_for_session(&mut self, session: &str, note: String) {
        if let Some(sc) = self.scope_of_session(session) {
            if sc != PARKED_SCOPE {
                self.scope_mut(&sc).notes.push(note);
            }
        }
    }
}

/// Fallback desktop User-Agent applied via CDP when headless Chrome launched without a process-level
/// `--user-agent` (so `Browser.getVersion().userAgent` still contains `HeadlessChrome`).
#[derive(Debug, Clone)]
pub(crate) struct DefaultUserAgent {
    pub user_agent: String,
    pub metadata: Value,
}

impl DefaultUserAgent {
    pub(crate) fn from_version(v: &Value) -> Option<Self> {
        let raw_ua = v["userAgent"].as_str()?;
        if !raw_ua.contains("HeadlessChrome") && !raw_ua.contains("HeadlessEdg") {
            return None;
        }
        let user_agent = raw_ua
            .replace("HeadlessChrome", "Chrome")
            .replace("HeadlessEdg", "Edg");
        let product = v["product"].as_str().unwrap_or("");
        let full_version = product
            .split_once('/')
            .map(|(_, ver)| ver.trim())
            .filter(|ver| !ver.is_empty())
            .unwrap_or("120.0.0.0");
        let major = full_version.split('.').next().filter(|m| !m.is_empty()).unwrap_or("120");
        let is_edge = product.starts_with("Edg/") || user_agent.contains("Edg/");
        let primary_brand = if is_edge { "Microsoft Edge" } else { "Google Chrome" };
        let (platform, platform_version) = if cfg!(windows) {
            ("Windows", "10.0.0")
        } else if cfg!(target_os = "macos") {
            ("macOS", "15.0.0")
        } else {
            ("Linux", "")
        };
        let architecture = if cfg!(target_arch = "aarch64") { "arm" } else { "x86" };
        let bitness = if cfg!(target_pointer_width = "64") { "64" } else { "32" };
        let metadata = json!({
            "brands": [
                {"brand": primary_brand, "version": major},
                {"brand": "Chromium", "version": major},
                {"brand": "Not:A-Brand", "version": "99"},
            ],
            "fullVersionList": [
                {"brand": primary_brand, "version": full_version},
                {"brand": "Chromium", "version": full_version},
                {"brand": "Not:A-Brand", "version": "99.0.0.0"},
            ],
            "fullVersion": full_version,
            "platform": platform,
            "platformVersion": platform_version,
            "architecture": architecture,
            "model": "",
            "mobile": false,
            "bitness": bitness,
            "wow64": false,
        });
        Some(Self { user_agent, metadata })
    }

    pub(crate) fn override_params(&self) -> Value {
        json!({
            "userAgent": self.user_agent,
            "userAgentMetadata": self.metadata,
        })
    }
}

pub(crate) struct Inner {
    pub cdp: Cdp,
    pub state: Mutex<State>,
    /// Bumped on every event a wait (or the live view) may care about
    pub version: watch::Sender<u64>,
    /// Hosts the browser may reach; empty: no limit
    pub allowed: Vec<String>,
    pub download_dir: Option<std::path::PathBuf>,
    /// Non-headless UA fallback when process-level `--user-agent` could not be injected at launch
    pub default_ua: Option<DefaultUserAgent>,
    /// Active CDP `Page.startScreencast` sessions: tab CDP session id -> merged CastConfig
    pub casting: Mutex<HashMap<String, crate::view::CastConfig>>,
    /// Serializes explicit `Target.createTarget` calls so newly spawned page targets attach under the caller's scope
    pub create_lock: tokio::sync::Mutex<()>,
    pub creating_scope: Mutex<Option<String>>,
    /// Per-scope tool execution locks
    pub scope_ops: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Inner {
    pub(crate) fn bump(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    fn handle(self: &Arc<Self>, ev: Event) {
        let p = &ev.params;
        let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
        match ev.method.as_str() {
            "Yi.disconnected" => self.state.lock().unwrap().disconnected = true,
            "Target.targetCreated" if p["targetInfo"]["type"] == "page" => {
                let id = p["targetInfo"]["targetId"].as_str().unwrap_or("").to_string();
                let opener_id = p["targetInfo"]["openerId"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                let creating = self.creating_scope.lock().unwrap().clone();
                let me = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = me.attach_page(&id, opener_id.as_deref(), creating.as_deref()).await {
                        eprintln!("[yi-browser] attach {id}: {e:#}");
                    }
                });
            }
            "Target.targetInfoChanged" => {
                let info = &p["targetInfo"];
                let mut st = self.state.lock().unwrap();
                if let Some(t) = st.tab_mut(info["targetId"].as_str().unwrap_or("")) {
                    t.url = info["url"].as_str().unwrap_or("").into();
                    // Without a parsed title Chrome reports the address; keep the one read from the page then
                    let title = info["title"].as_str().unwrap_or("");
                    if !t.url.contains(title) || t.title.is_empty() {
                        t.title = title.into();
                    }
                }
                drop(st);
                self.bump();
            }
            "Target.targetDestroyed" => {
                let id = s("targetId");
                let mut st = self.state.lock().unwrap();
                st.pending_target_scopes.remove(&id);
                st.dialogs.remove(&id);
                if let Some(i) = st.tabs.iter().position(|t| t.target_id == id) {
                    let t = st.tabs.remove(i);
                    st.refs.invalidate_tab(&id);
                    st.session_tab.retain(|_, tab| *tab != id);
                    st.dialogs.retain(|_, d| d.session != t.session);
                    if t.scope != PARKED_SCOPE {
                        let next_cur = st.tabs.iter().rev().find(|x| x.scope == t.scope).map(|x| x.target_id.clone());
                        let left = st
                            .tabs
                            .iter()
                            .filter(|x| x.scope == t.scope)
                            .map(|x| format!("{} {}", x.id, crate::clip(&x.url, 80)))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let sc = st.scope_mut(&t.scope);
                        if sc.current.as_deref() == Some(id.as_str()) {
                            // The live view keeps showing a tab; the AI is told before it acts on one it didn't pick
                            sc.current = next_cur;
                            sc.tab_gone = Some(if left.is_empty() {
                                format!("Current tab {} ({}) was closed and no other tabs remain; use browser_tabs action=new to open one", t.id, crate::clip(&t.url, 120))
                            } else {
                                format!("Current tab {} ({}) was closed (by the page or user). Remaining tabs: {left}. Use browser_tabs action=select to choose one before continuing", t.id, crate::clip(&t.url, 120))
                            });
                        }
                    }
                    st.requests.remove(&id);
                }
                drop(st);
                self.bump();
            }
            "Target.attachedToTarget" if p["targetInfo"]["type"] == "iframe" => {
                let Some(parent) = ev.session.clone() else { return };
                let child = s("sessionId");
                let frame = p["targetInfo"]["targetId"].as_str().unwrap_or("").to_string();
                {
                    let mut st = self.state.lock().unwrap();
                    let Some(tab) = st.session_tab.get(&parent).cloned() else { return };
                    st.oopif.insert(frame, child.clone());
                    st.session_tab.insert(child.clone(), tab);
                }
                let me = self.clone();
                let waiting = p["waitingForDebugger"].as_bool().unwrap_or(false);
                tokio::spawn(async move {
                    let _ = me.enable_session(&child, None).await;
                    if waiting {
                        // Paused so the allowlist guard is in before the frame's first script
                        let _ = me.cdp.call(Some(&child), "Runtime.runIfWaitingForDebugger", json!({})).await;
                    }
                });
            }
            "Target.attachedToTarget" if p["targetInfo"]["type"] == "worker" => {
                let child = s("sessionId");
                let scope_hint = {
                    let mut st = self.state.lock().unwrap();
                    st.workers.insert(child.clone());
                    if let Some(parent) = ev.session.as_ref() {
                        if let Some(tab) = st.session_tab.get(parent).cloned() {
                            st.session_tab.insert(child.clone(), tab);
                        }
                    }
                    st.scope_of_session(&child)
                };
                let me = self.clone();
                tokio::spawn(async move {
                    let _ = me.set_fetch(&child, me.fetch_wanted_for_session(&child, scope_hint.as_deref())).await;
                    let _ = me.cdp.call(Some(&child), "Runtime.runIfWaitingForDebugger", json!({})).await;
                });
            }
            "Target.detachedFromTarget" => {
                let sid = s("sessionId");
                self.cdp.session_detached(&sid);
                let mut st = self.state.lock().unwrap();
                st.workers.remove(&sid);
                st.oopif.retain(|_, v| *v != sid);
                st.session_tab.remove(&sid);
                st.refs.invalidate(&sid, None);
                st.contexts.retain(|(s, _), _| *s != sid);
                for t in st.tabs.iter_mut() {
                    if t.frame.as_ref().is_some_and(|f| f.session == sid) {
                        t.frame = None;
                    }
                }
            }
            "Page.frameNavigated" => {
                let Some(sid) = ev.session else { return };
                let frame = &p["frame"];
                let fid = frame["id"].as_str().unwrap_or("");
                let mut st = self.state.lock().unwrap();
                let main = frame["parentId"].is_null() && st.tabs.iter().any(|t| t.session == sid);
                if main {
                    let target = st.session_tab.get(&sid).cloned().unwrap_or_default();
                    st.refs.invalidate_tab(&target);
                    if let Some(t) = st.tab_mut(&target) {
                        t.frame = None;
                        t.main_frame = fid.into();
                        t.url = frame["url"].as_str().unwrap_or("").into();
                        t.lifecycle.clear();
                        t.navs += 1;
                        t.errors = 0;
                        t.crashed = false;
                        // A page restored from the back/forward cache sends no lifecycle events again
                        if p["type"] == "BackForwardCacheRestore" {
                            t.lifecycle.extend(["DOMContentLoaded", "load", "networkIdle"].map(String::from));
                        }
                    }
                } else {
                    st.refs.invalidate(&sid, Some(fid));
                }
                drop(st);
                self.bump();
            }
            "Page.navigatedWithinDocument" => {
                let Some(sid) = ev.session else { return };
                let mut st = self.state.lock().unwrap();
                if let Some(t) = st.tabs.iter_mut().find(|t| t.session == sid && t.main_frame == p["frameId"].as_str().unwrap_or("")) {
                    t.url = s("url");
                }
                drop(st);
                self.bump();
            }
            "Page.lifecycleEvent" => {
                let Some(sid) = ev.session else { return };
                let mut st = self.state.lock().unwrap();
                let mut loaded = false;
                if let Some(t) = st.tabs.iter_mut().find(|t| t.session == sid && t.main_frame == p["frameId"].as_str().unwrap_or("")) {
                    let name = s("name");
                    if name == "init" {
                        t.lifecycle.clear();
                    }
                    loaded = name == "DOMContentLoaded" || name == "load";
                    t.lifecycle.insert(name);
                }
                drop(st);
                self.bump();
                if loaded {
                    // Target.targetInfoChanged doesn't always carry the parsed title; the live view shows it
                    let me = self.clone();
                    tokio::spawn(async move {
                        let r = me.cdp.call(Some(&sid), "Runtime.evaluate", json!({"expression": "document.title", "returnByValue": true})).await;
                        if let Some(title) = r.ok().and_then(|v| v["result"]["value"].as_str().map(String::from)) {
                            if let Some(t) = me.state.lock().unwrap().tabs.iter_mut().find(|t| t.session == sid) {
                                t.title = title;
                            }
                            me.bump();
                        }
                    });
                }
            }
            "Page.javascriptDialogOpening" => {
                let Some(sid) = ev.session else { return };
                let kind = s("type");
                let message = s("message");
                if kind == "alert" || kind == "beforeunload" {
                    // Auto-accept alert and beforeunload dialogs since they only wait for OK
                    self.cdp.notify(Some(&sid), "Page.handleJavaScriptDialog", json!({"accept": true}));
                    let mut st = self.state.lock().unwrap();
                    st.push_note_for_session(
                        &sid,
                        format!("Page opened {kind} dialog (auto-accepted): {}", crate::clip(&message, 500)),
                    );
                } else {
                    let mut st = self.state.lock().unwrap();
                    if let Some(target_id) = st.session_tab.get(&sid).cloned() {
                        st.dialogs.insert(
                            target_id,
                            Dialog { kind, message, default_prompt: s("defaultPrompt"), session: sid },
                        );
                    }
                }
                self.bump();
            }
            "Page.javascriptDialogClosed" => {
                let mut st = self.state.lock().unwrap();
                if let Some(sid) = ev.session.as_deref() {
                    if let Some(tid) = st.session_tab.get(sid).cloned() {
                        st.dialogs.remove(&tid);
                    }
                    st.dialogs.retain(|_, d| d.session != sid);
                } else {
                    st.dialogs.clear();
                }
                drop(st);
                self.bump();
            }
            "Inspector.targetCrashed" => {
                let Some(sid) = ev.session else { return };
                let mut st = self.state.lock().unwrap();
                let note_info = st.tabs.iter_mut().find(|t| t.session == sid).map(|t| {
                    t.crashed = true;
                    (
                        t.scope.clone(),
                        format!("Tab {} crashed ({}); use browser_open action=reload to reload it", t.id, crate::clip(&t.url, 120)),
                    )
                });
                if let Some((sc, note)) = note_info {
                    if sc != PARKED_SCOPE {
                        st.scope_mut(&sc).notes.push(note);
                    }
                }
                drop(st);
                self.bump();
            }
            "Input.dragIntercepted" => {
                self.state.lock().unwrap().drag_data = Some(p["data"].clone());
                self.bump();
            }
            "Fetch.authRequired" => {
                if let Some(sid) = ev.session.as_deref() {
                    self.on_auth(sid, p);
                }
            }
            "Runtime.consoleAPICalled" => {
                let Some(sid) = ev.session else { return };
                let text = p["args"].as_array().map(|a| a.iter().map(remote_text).collect::<Vec<_>>().join(" ")).unwrap_or_default();
                let line = format!("[{}] {}", s("type"), crate::clip(&text, 2000));
                if matches!(s("type").as_str(), "error" | "assert") {
                    if let Some(t) = self.state.lock().unwrap().tab_of_session(&sid) {
                        t.errors += 1;
                    }
                }
                self.push_console(&sid, line);
            }
            "Runtime.executionContextCreated" => {
                let Some(sid) = ev.session else { return };
                let c = &p["context"];
                if c["auxData"]["isDefault"].as_bool() == Some(true) {
                    if let (Some(f), Some(id)) = (c["auxData"]["frameId"].as_str(), c["id"].as_i64()) {
                        self.state.lock().unwrap().contexts.insert((sid, f.to_string()), id);
                    }
                }
            }
            "Runtime.executionContextDestroyed" => {
                let Some(sid) = ev.session else { return };
                let id = p["executionContextId"].as_i64();
                self.state.lock().unwrap().contexts.retain(|(s, _), v| !(*s == sid && Some(*v) == id));
            }
            "Runtime.executionContextsCleared" => {
                let Some(sid) = ev.session else { return };
                self.state.lock().unwrap().contexts.retain(|(s, _), _| *s != sid);
            }
            "Page.screencastFrame" => {
                if let Some(sid) = ev.session.as_deref() {
                    self.on_frame(sid, p);
                }
            }
            "Network.requestWillBeSent" | "Network.responseReceived" | "Network.loadingFinished" | "Network.loadingFailed" => {
                if let Some(sid) = ev.session.as_deref() {
                    self.on_network(sid, &ev.method, p);
                }
            }
            "Fetch.requestPaused" => {
                if let Some(sid) = ev.session.as_deref() {
                    self.on_paused(sid, p);
                }
            }
            "Browser.downloadWillBegin" | "Browser.downloadProgress" => self.on_download(&ev.method, p),
            "Runtime.exceptionThrown" => {
                let Some(sid) = ev.session else { return };
                let d = &p["exceptionDetails"];
                let text = d["exception"]["description"].as_str().or(d["text"].as_str()).unwrap_or("").to_string();
                if let Some(t) = self.state.lock().unwrap().tab_of_session(&sid) {
                    t.errors += 1;
                }
                self.push_console(&sid, format!("[exception] {}", crate::clip(&text, 2000)));
            }
            _ => {}
        }
    }

    pub(crate) fn push_console(&self, session: &str, line: String) {
        let mut st = self.state.lock().unwrap();
        if let Some(t) = st.tab_of_session(session) {
            t.console.push_back(line);
            while t.console.len() > CONSOLE_LIMIT {
                t.console.pop_front();
            }
        }
        drop(st);
        self.bump();
    }

    async fn enable_session(&self, sid: &str, scope_hint: Option<&str>) -> Result<()> {
        let c = &self.cdp;
        // Apply fallback UA before domain enables to minimize the first-request race window
        if let Some(ref ua) = self.default_ua {
            let _ = c.call(Some(sid), "Emulation.setUserAgentOverride", ua.override_params()).await;
        }
        c.call(Some(sid), "Page.enable", json!({})).await?;
        c.call(Some(sid), "Runtime.enable", json!({})).await?;
        c.call(Some(sid), "DOM.enable", json!({})).await?;
        c.call(Some(sid), "Accessibility.enable", json!({})).await?;
        c.call(Some(sid), "Page.setLifecycleEventsEnabled", json!({"enabled": true})).await?;
        c.call(Some(sid), "Network.enable", json!({})).await?;
        let guard = !self.allowed.is_empty();
        if guard {
            c.call(Some(sid), "Page.addScriptToEvaluateOnNewDocument", json!({"source": crate::net::guard_script(&self.allowed), "runImmediately": true})).await?;
        }
        if self.fetch_wanted_for_session(sid, scope_hint) {
            self.set_fetch(sid, true).await?;
        }
        // With an allowlist, dedicated workers are attached too so their requests are intercepted
        let filter = if guard { json!([{"type": "iframe"}, {"type": "worker"}]) } else { json!([{"type": "iframe"}]) };
        c.call(Some(sid), "Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": guard, "flatten": true, "filter": filter})).await?;
        Ok(())
    }

    pub(crate) fn scope_op(&self, scope: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.scope_ops
            .lock()
            .unwrap()
            .entry(scope.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(crate) async fn create_target_in_scope(self: &Arc<Self>, scope: &str) -> Result<String> {
        let _guard = self.create_lock.lock().await;
        *self.creating_scope.lock().unwrap() = Some(scope.to_string());
        let res = self.cdp.call(None, "Target.createTarget", json!({"url": "about:blank"})).await;
        *self.creating_scope.lock().unwrap() = None;
        let r = res?;
        let target = r["targetId"].as_str().unwrap_or("").to_string();
        if target.is_empty() {
            bail!("Target.createTarget returned no targetId");
        }
        {
            let mut st = self.state.lock().unwrap();
            if let Some(t) = st.tabs.iter_mut().find(|t| t.target_id == target) {
                t.scope = scope.to_string();
            } else {
                st.pending_target_scopes.insert(target.clone(), scope.to_string());
            }
        }
        Ok(target)
    }

    async fn attach_page(self: &Arc<Self>, target: &str, opener_id: Option<&str>, creating_hint: Option<&str>) -> Result<()> {
        let prelim_scope = {
            let mut st = self.state.lock().unwrap();
            if st.tab(target).is_some() || !st.attaching.insert(target.to_string()) {
                return Ok(());
            }
            st.pending_target_scopes
                .get(target)
                .cloned()
                .or_else(|| opener_id.and_then(|oid| st.tab(oid).map(|t| t.scope.clone())))
                .or_else(|| creating_hint.map(str::to_string))
                .unwrap_or_else(|| DEFAULT_SCOPE.to_string())
        };
        let r = async {
            let a = self.cdp.call(None, "Target.attachToTarget", json!({"targetId": target, "flatten": true})).await?;
            let sid = a["sessionId"].as_str().ok_or_else(|| anyhow!("Target.attachToTarget returned no sessionId"))?.to_string();
            self.state.lock().unwrap().session_tab.insert(sid.clone(), target.to_string());
            self.enable_session(&sid, Some(&prelim_scope)).await?;
            // Crash events, and pages that act as focused even when the window isn't (a headed window behind
            // others, background tabs): focus/blur handlers, document.hasFocus() and timers keep working
            let _ = self.cdp.call(Some(&sid), "Inspector.enable", json!({})).await;
            let _ = self.cdp.call(Some(&sid), "Emulation.setFocusEmulationEnabled", json!({"enabled": true})).await;
            let e = self
                .state
                .lock()
                .unwrap()
                .scopes
                .get(&prelim_scope)
                .map(|s| s.emulation.clone())
                .unwrap_or_default();
            if e.any() {
                crate::extra::apply_emulation(&self.cdp, &sid, &e, self.default_ua.as_ref()).await?;
            }
            let tree = self.cdp.call(Some(&sid), "Page.getFrameTree", json!({})).await?;
            let frame = &tree["frameTree"]["frame"];
            Ok::<_, anyhow::Error>((sid, frame["id"].as_str().unwrap_or("").to_string(), frame["url"].as_str().unwrap_or("").to_string()))
        }
        .await;
        let resync_fetch = {
            let mut st = self.state.lock().unwrap();
            st.attaching.remove(target);
            let scope = st
                .pending_target_scopes
                .remove(target)
                .or_else(|| opener_id.and_then(|oid| st.tab(oid).map(|t| t.scope.clone())))
                .unwrap_or_else(|| prelim_scope.clone());
            let (sid, frame, url) = r?;
            let resync_fetch = if scope != prelim_scope {
                let was = self.fetch_wanted_in_state(&st, Some(&prelim_scope));
                let now = self.fetch_wanted_in_state(&st, Some(&scope));
                (was != now).then_some((sid.clone(), now))
            } else {
                None
            };
            st.next_tab += 1;
            let id = format!("t{}", st.next_tab);
            st.tabs.push(Tab {
                id: id.clone(),
                scope: scope.clone(),
                target_id: target.into(),
                session: sid,
                url: url.clone(),
                title: String::new(),
                main_frame: frame,
                lifecycle: HashSet::new(),
                navs: 0,
                console: VecDeque::new(),
                shots: HashMap::new(),
                frame: None,
                last_snapshot: None,
                doc_status: None,
                errors: 0,
                crashed: false,
            });
            if scope != PARKED_SCOPE {
                let sc = st.scope_mut(&scope);
                if sc.current.is_none() {
                    sc.current = Some(target.into());
                } else if opener_id.is_some() {
                    sc.notes.push(format!("{NEW_TAB_NOTE_PREFIX}{id} ({url}); use browser_tabs to switch to it if needed"));
                }
            }
            resync_fetch
        };
        if let Some((sid_resync, wanted)) = resync_fetch {
            let _ = self.set_fetch(&sid_resync, wanted).await;
        }
        self.bump();
        Ok(())
    }
}

/// Text of a console argument (Runtime.RemoteObject)
fn remote_text(v: &Value) -> String {
    match v["value"].as_str() {
        Some(s) => s.to_string(),
        None if !v["value"].is_null() => v["value"].to_string(),
        None => v["description"].as_str().or(v["unserializableValue"].as_str()).unwrap_or(v["type"].as_str().unwrap_or("")).to_string(),
    }
}

/// Process-tree hooks supplied by the host (job object / process group), so the browser dies with the daemon
pub struct Hooks<'a> {
    pub prepare: &'a (dyn Fn(&mut Command) + Sync),
    pub attach: &'a (dyn Fn(&Child) -> Box<dyn std::any::Any + Send + Sync> + Sync),
}

struct CoreProcess {
    child: tokio::sync::Mutex<Option<Child>>,
    /// The private X server of a headed browser on a Linux host without a display
    display: tokio::sync::Mutex<Option<Child>>,
    _tree: Box<dyn std::any::Any + Send + Sync>,
}

pub struct Browser {
    pub(crate) inner: Arc<Inner>,
    proc: Arc<CoreProcess>,
    pub options: LaunchOptions,
    pub version: String,
    pub debug_port: u16,
    transport: CdpTransport,
    pub(crate) scope: String,
    /// Tool calls are serialized per scope so independent scopes on a shared profile don't block one another
    pub(crate) op: Arc<tokio::sync::Mutex<()>>,
}

struct ConnectedBrowser {
    child: Child,
    tree: Box<dyn std::any::Any + Send + Sync>,
    cdp: Cdp,
    rx: mpsc::UnboundedReceiver<Event>,
    version: Value,
    debug_port: u16,
    transport: CdpTransport,
}

fn parse_ws_port(ws_url: &str) -> u16 {
    ws_url
        .strip_prefix("ws://127.0.0.1:")
        .or_else(|| ws_url.strip_prefix("ws://localhost:"))
        .and_then(|rest| rest.split('/').next())
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(0)
}

async fn connect_tcp(options: &LaunchOptions, hooks: &Hooks<'_>) -> Result<ConnectedBrowser> {
    let spawned = launch::spawn(options, hooks.prepare).await?;
    let tree = (hooks.attach)(&spawned.child);
    let (tx, rx) = mpsc::unbounded_channel();
    let cdp = Cdp::connect(&spawned.ws_url, move |ev| {
        let _ = tx.send(ev);
    })
    .await?;
    let version = cdp.call(None, "Browser.getVersion", json!({})).await?;
    let debug_port = parse_ws_port(&spawned.ws_url);
    Ok(ConnectedBrowser {
        child: spawned.child,
        tree,
        cdp,
        rx,
        version,
        debug_port,
        transport: CdpTransport::Tcp,
    })
}

#[cfg(unix)]
async fn connect_pipe(options: &LaunchOptions, hooks: &Hooks<'_>) -> Result<ConnectedBrowser> {
    let mut spawned = launch::spawn_pipe(options, hooks.prepare).await?;
    let tree = (hooks.attach)(&spawned.child);
    let (tx, rx) = mpsc::unbounded_channel();
    let cdp = match Cdp::connect_pipe(spawned.reader, spawned.writer, move |ev| {
        let _ = tx.send(ev);
    })
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let _ = spawned.child.kill().await;
            let _ = spawned.child.wait().await;
            return Err(e);
        }
    };
    let version = match cdp.call(None, "Browser.getVersion", json!({})).await {
        Ok(v) => v,
        Err(e) => {
            // If Chrome exited right after launch (e.g., ProcessSingleton profile lock), surface stderr.
            for _ in 0..4 {
                if let Ok(Some(status)) = spawned.child.try_wait() {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    return Err(launch::format_exit_error(status, &spawned.stderr_tail));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = spawned.child.kill().await;
            let _ = spawned.child.wait().await;
            return Err(e.context("Browser CDP pipe handshake failed"));
        }
    };
    Ok(ConnectedBrowser {
        child: spawned.child,
        tree,
        cdp,
        rx,
        version,
        debug_port: 0,
        transport: CdpTransport::Pipe,
    })
}

impl Browser {
    /// Launch Chrome over TCP WebSocket (`CdpTransport::Tcp`) to preserve `devtools_target()` / F12
    /// DevTools compatibility. Callers that prefer `--remote-debugging-pipe` without binding a loopback
    /// TCP port can use [`Browser::launch_pipe`] or [`Browser::launch_with_transport`].
    pub async fn launch(options: LaunchOptions, hooks: Hooks<'_>) -> Result<Browser> {
        Self::launch_with_transport(options, hooks, CdpTransport::Tcp).await
    }

    pub async fn launch_pipe(options: LaunchOptions, hooks: Hooks<'_>) -> Result<Browser> {
        Self::launch_with_transport(options, hooks, CdpTransport::Pipe).await
    }

    pub async fn launch_with_transport(
        mut options: LaunchOptions,
        hooks: Hooks<'_>,
        transport: CdpTransport,
    ) -> Result<Browser> {
        let mut display = None;
        let mut xvfb_tree = None;
        if !options.headless {
            if let Some((child, name)) = launch::private_display(&options, hooks.prepare).await? {
                xvfb_tree = Some((hooks.attach)(&child));
                options.env.push(("DISPLAY".into(), name));
                display = Some(child);
            }
        }
        let connected = match transport {
            CdpTransport::Tcp => connect_tcp(&options, &hooks).await?,
            CdpTransport::Pipe => {
                #[cfg(unix)]
                {
                    connect_pipe(&options, &hooks).await?
                }
                #[cfg(not(unix))]
                {
                    bail!("CDP pipe transport (--remote-debugging-pipe) is only supported on Unix platforms");
                }
            }
            CdpTransport::Auto => {
                #[cfg(unix)]
                {
                    match connect_pipe(&options, &hooks).await {
                        Ok(conn) => conn,
                        Err(pipe_err) => {
                            if !launch::should_fallback_to_tcp(CdpTransport::Auto, &pipe_err) {
                                return Err(pipe_err);
                            }
                            eprintln!(
                                "[yi-browser] pipe transport failed ({pipe_err:#}); falling back to TCP WebSocket"
                            );
                            connect_tcp(&options, &hooks).await.map_err(|tcp_err| {
                                anyhow!(
                                    "CDP pipe launch failed ({pipe_err:#}); TCP fallback also failed: {tcp_err:#}"
                                )
                            })?
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    connect_tcp(&options, &hooks).await?
                }
            }
        };
        let ConnectedBrowser {
            child,
            tree,
            cdp,
            mut rx,
            version: v,
            debug_port,
            transport: active_transport,
        } = connected;
        let tree: Box<dyn std::any::Any + Send + Sync> = Box::new((tree, xvfb_tree));
        let default_ua = if options.headless && !launch::has_user_agent_arg(&options.extra_args) {
            DefaultUserAgent::from_version(&v)
        } else {
            None
        };
        let (version, _) = watch::channel(0);
        let inner = Arc::new(Inner {
            cdp,
            state: Mutex::new(State::default()),
            version,
            allowed: options.allowed_domains.iter().map(|d| d.trim().to_ascii_lowercase()).filter(|d| !d.is_empty()).collect(),
            download_dir: options.download_dir.clone(),
            default_ua,
            casting: Mutex::new(HashMap::new()),
            create_lock: tokio::sync::Mutex::new(()),
            creating_scope: Mutex::new(None),
            scope_ops: Mutex::new(HashMap::new()),
        });
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let Some(inner) = weak.upgrade() else { break };
                inner.handle(ev);
            }
        });
        // Before any page loads: where downloads go
        let downloads = match &options.download_dir {
            Some(d) => {
                std::fs::create_dir_all(d)?;
                json!({"behavior": "allowAndName", "downloadPath": d.to_string_lossy(), "eventsEnabled": true})
            }
            None => json!({"behavior": "deny", "eventsEnabled": true}),
        };
        inner.cdp.call(None, "Browser.setDownloadBehavior", downloads).await?;
        inner.cdp.call(None, "Target.setDiscoverTargets", json!({"discover": true})).await?;
        crate::view::spawn_caster(Arc::downgrade(&inner));
        let op = inner.scope_op(DEFAULT_SCOPE);
        let proc = Arc::new(CoreProcess {
            child: tokio::sync::Mutex::new(Some(child)),
            display: tokio::sync::Mutex::new(display),
            _tree: tree,
        });
        let b = Browser {
            inner,
            proc,
            options,
            version: v["product"].as_str().unwrap_or("").to_string(),
            debug_port,
            transport: active_transport,
            scope: DEFAULT_SCOPE.to_string(),
            op,
        };
        // The first about:blank tab
        b.wait_until(Duration::from_secs(10), |st| st.current_tab_in(DEFAULT_SCOPE).is_some()).await.map_err(|_| anyhow!("Browser did not open an initial tab"))?;
        Ok(b)
    }

    /// The resolved CDP transport backing this browser (`Pipe` or `Tcp`).
    pub fn transport(&self) -> CdpTransport {
        self.transport
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    fn handle_for_scope(&self, scope: &str) -> Browser {
        let op = self.inner.scope_op(scope);
        Browser {
            inner: self.inner.clone(),
            proc: self.proc.clone(),
            options: self.options.clone(),
            version: self.version.clone(),
            debug_port: self.debug_port,
            transport: self.transport,
            scope: scope.to_string(),
            op,
        }
    }

    /// Move untouched initial `DEFAULT_SCOPE` tab(s) into `PARKED_SCOPE` so a shared profile Chrome starts clean for
    /// multi-scope consumers and reuses the warm `about:blank` tab on first `open_scope`.
    pub fn park_initial_tab(&self) {
        let mut st = self.state();
        for t in st.tabs.iter_mut() {
            if t.scope == DEFAULT_SCOPE && (t.url.is_empty() || t.url == "about:blank") {
                t.scope = PARKED_SCOPE.to_string();
            }
        }
        st.scopes.remove(DEFAULT_SCOPE);
        drop(st);
        self.inner.bump();
    }

    /// Acquire a scoped view/tab-group handle on this Chrome process, claiming a warm parked tab or creating a fresh
    /// `about:blank` tab if `scope` has none yet.
    pub async fn open_scope(&self, scope: &str) -> Result<Browser> {
        enum FastOpen {
            Existing,
            ClaimedParked { sess: String, want_fetch: bool },
            NeedCreate,
        }
        let fast = {
            let mut st = self.state();
            if let Some(first_tid) = st.tabs.iter().find(|t| t.scope == scope).map(|t| t.target_id.clone()) {
                let valid_cur = st
                    .scopes
                    .get(scope)
                    .and_then(|s| s.current.as_deref())
                    .is_some_and(|c| st.tabs.iter().any(|t| t.target_id == c && t.scope == scope));
                if !valid_cur {
                    st.scope_mut(scope).current = Some(first_tid);
                }
                FastOpen::Existing
            } else if let Some((parked_tid, parked_sess)) = st.tabs.iter_mut().find(|t| t.scope == PARKED_SCOPE).map(|t| {
                t.scope = scope.to_string();
                (t.target_id.clone(), t.session.clone())
            }) {
                let want_fetch = self.inner.fetch_wanted_in_state(&st, Some(scope));
                let sc = st.scope_mut(scope);
                sc.current = Some(parked_tid);
                sc.tab_gone = None;
                FastOpen::ClaimedParked {
                    sess: parked_sess,
                    want_fetch,
                }
            } else {
                FastOpen::NeedCreate
            }
        };
        match fast {
            FastOpen::Existing => return Ok(self.handle_for_scope(scope)),
            FastOpen::ClaimedParked { sess, want_fetch } => {
                if want_fetch {
                    let _ = self.inner.set_fetch(&sess, true).await;
                }
                self.inner.bump();
                return Ok(self.handle_for_scope(scope));
            }
            FastOpen::NeedCreate => {}
        }
        let tid = self.inner.create_target_in_scope(scope).await?;
        self.wait_until(Duration::from_secs(10), |st| st.tab(&tid).is_some()).await?;
        {
            let mut st = self.state();
            if let Some(t) = st.tabs.iter_mut().find(|t| t.target_id == tid) {
                t.scope = scope.to_string();
            }
            let sc = st.scope_mut(scope);
            sc.current = Some(tid);
            sc.tab_gone = None;
        }
        self.inner.bump();
        Ok(self.handle_for_scope(scope))
    }

    /// Close all tabs owned by `self.scope` without terminating the shared Chrome process (spawns a fresh blank tab in
    /// `PARKED_SCOPE` before closing the very last active tab so headless Chrome stays warm without leaking history,
    /// `sessionStorage`, or pending modal JS dialogs).
    pub async fn close_scope(&self) {
        if self.scope == PARKED_SCOPE {
            return;
        }
        let (targets, has_other_tabs) = {
            let mut st = self.state();
            st.scopes.remove(&self.scope);
            let targets: Vec<(String, String, bool)> = st
                .tabs
                .iter()
                .filter(|t| t.scope == self.scope)
                .map(|t| (t.target_id.clone(), t.session.clone(), st.dialogs.contains_key(&t.target_id)))
                .collect();
            let has_other = st.tabs.iter().any(|t| t.scope != self.scope);
            (targets, has_other)
        };
        self.inner.scope_ops.lock().unwrap().remove(&self.scope);
        if targets.is_empty() {
            self.inner.bump();
            return;
        }
        if !has_other_tabs {
            if let Ok(parked_tid) = self.inner.create_target_in_scope(PARKED_SCOPE).await {
                let _ = self.wait_until(Duration::from_secs(5), |st| st.tab(&parked_tid).is_some()).await;
            }
        }
        {
            let mut st = self.state();
            for (tid, sess, _) in &targets {
                st.pending_target_scopes.remove(tid);
                st.tabs.retain(|t| &t.target_id != tid);
                st.session_tab.retain(|_, tab| tab != tid);
                st.dialogs.remove(tid);
                st.dialogs.retain(|_, d| &d.session != sess);
                st.refs.invalidate_tab(tid);
                st.requests.remove(tid);
            }
        }
        for (tid, sess, had_dialog) in targets {
            if had_dialog {
                self.cdp().notify(Some(&sess), "Page.handleJavaScriptDialog", json!({"accept": false}));
            }
            let _ = self.cdp().call(None, "Target.closeTarget", json!({"targetId": tid})).await;
        }
        self.inner.bump();
    }

    /// Number of non-parked consumer scopes that currently own at least one tab.
    pub fn active_scope_count(&self) -> usize {
        let st = self.state();
        let mut scopes: HashSet<&str> = HashSet::new();
        for t in &st.tabs {
            if t.scope != PARKED_SCOPE {
                scopes.insert(t.scope.as_str());
            }
        }
        scopes.len()
    }

    pub fn current_target_id(&self) -> Option<String> {
        self.state().current_tab_in(&self.scope).map(|t| t.target_id.clone())
    }

    pub fn devtools_target(&self) -> Option<(u16, String)> {
        if self.debug_port == 0 {
            return None;
        }
        let target_id = self.state().current_tab_in(&self.scope).map(|t| t.target_id.clone())?;
        Some((self.debug_port, target_id))
    }

    pub fn alive(&self) -> bool {
        !self.inner.cdp.is_closed() && !self.inner.state.lock().unwrap().disconnected
    }

    /// `alive`, plus the process hasn't exited and answers within a few seconds (a hung browser keeps its socket
    /// open)
    pub async fn healthy(&self) -> bool {
        if !self.alive() {
            return false;
        }
        if let Some(c) = self.proc.child.lock().await.as_mut() {
            if !matches!(c.try_wait(), Ok(None)) {
                return false;
            }
        }
        self.inner.cdp.call_within(None, "Browser.getVersion", json!({}), Duration::from_secs(5)).await.is_ok()
    }

    /// Close politely so cookies reach the profile, then make sure the process is gone
    pub async fn close(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(3), self.inner.cdp.call(None, "Browser.close", json!({}))).await;
        if let Some(mut child) = self.proc.child.lock().await.take() {
            if tokio::time::timeout(Duration::from_secs(5), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        }
        if let Some(mut x) = self.proc.display.lock().await.take() {
            let _ = x.kill().await;
        }
    }

    pub fn headless(&self) -> bool {
        self.options.headless
    }

    pub(crate) fn cdp(&self) -> &Cdp {
        &self.inner.cdp
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    /// Wait until `cond` holds, re-checking after every relevant event
    pub(crate) async fn wait_until(&self, timeout: Duration, cond: impl Fn(&State) -> bool) -> Result<()> {
        let mut rx = self.inner.version.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if cond(&self.state()) {
                return Ok(());
            }
            if self.state().disconnected {
                bail!("Browser exited");
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => bail!("Browser exited"),
                Err(_) => bail!("Timed out"),
            }
        }
    }

    /// The current tab, or an error the model can act on
    pub(crate) fn current(&self) -> Result<Tab> {
        let mut st = self.state();
        if let Some(g) = st.scope_mut(&self.scope).tab_gone.take() {
            bail!("{g}");
        }
        let t = st.current_tab_in(&self.scope).cloned().ok_or_else(|| anyhow!("No open tabs; use browser_tabs action=new to open one"))?;
        if t.crashed {
            bail!("Tab {} crashed; use browser_open action=reload to reload it", t.id);
        }
        Ok(t)
    }

    /// The current tab without the closed/crashed checks (reload of a crashed page, tab listing)
    pub(crate) fn current_raw(&self) -> Result<Tab> {
        self.state().current_tab_in(&self.scope).cloned().ok_or_else(|| anyhow!("No open tabs; use browser_tabs action=new to open one"))
    }

    /// Any attached page tab in this Chrome instance (for browser-wide cookie/cache commands when the caller handle is parked)
    pub(crate) fn any_tab_raw(&self) -> Result<Tab> {
        let st = self.state();
        st.current_tab_in(&self.scope)
            .or_else(|| st.tabs.first())
            .cloned()
            .ok_or_else(|| anyhow!("No open tabs"))
    }

    pub(crate) fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.state().scope_mut(&self.scope).notes)
    }

    pub fn pending_dialog(&self) -> Option<Dialog> {
        self.state().dialog_in(&self.scope)
    }

    /// Current tabs in this scope as (id, url, title, current)
    pub fn tab_list(&self) -> Vec<(String, String, String, bool)> {
        let st = self.state();
        let cur = st.scopes.get(&self.scope).and_then(|s| s.current.as_deref());
        st.tabs
            .iter()
            .filter(|t| t.scope == self.scope)
            .map(|t| (t.id.clone(), t.url.clone(), t.title.clone(), cur == Some(t.target_id.as_str())))
            .collect()
    }

    /// Every non-parked `(scope, url, is_current_in_scope)` across all scopes, used to reopen tabs after a headed/headless restart
    pub fn all_scoped_tabs(&self) -> Vec<(String, String, bool)> {
        let st = self.state();
        st.tabs
            .iter()
            .filter(|t| t.scope != PARKED_SCOPE)
            .map(|t| {
                let cur = st
                    .scopes
                    .get(&t.scope)
                    .and_then(|s| s.current.as_deref())
                    == Some(t.target_id.as_str());
                (t.scope.clone(), t.url.clone(), cur)
            })
            .collect()
    }

    pub fn current_url(&self) -> String {
        self.state().current_tab_in(&self.scope).map(|t| t.url.clone()).unwrap_or_default()
    }

    /// Evaluate an expression in a session's main world and return its value
    pub(crate) async fn eval(&self, session: &str, expr: &str) -> Result<Value> {
        let r = self
            .cdp()
            .call(Some(session), "Runtime.evaluate", json!({"expression": expr, "returnByValue": true, "awaitPromise": true}))
            .await?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("{ERR_PAGE_SCRIPT} {}", e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or(""));
        }
        Ok(r["result"]["value"].clone())
    }

    /// Call `function` with `this` = the object, returning its value
    pub(crate) async fn call_on(&self, session: &str, object: &str, function: &str, args: Vec<Value>) -> Result<Value> {
        let args: Vec<Value> = args.into_iter().map(|v| json!({"value": v})).collect();
        let r = self
            .cdp()
            .call(
                Some(session),
                "Runtime.callFunctionOn",
                json!({"objectId": object, "functionDeclaration": function, "arguments": args, "returnByValue": true, "awaitPromise": true}),
            )
            .await?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("{ERR_PAGE_SCRIPT} {}", e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or(""));
        }
        Ok(r["result"]["value"].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(session: &str, frame: &str, backend: i64) -> RefEntry {
        RefEntry { tab: "T".into(), session: session.into(), frame: frame.into(), backend, role: "button".into(), name: "OK".into(), unique: true, valid: true }
    }

    #[test]
    fn refs_survive_while_the_node_lives_and_never_recycle() {
        let mut r = Refs::default();
        let a = r.assign(entry("s", "f", 1));
        let b = r.assign(entry("s", "f", 2));
        assert_eq!((a.as_str(), b.as_str()), ("e1", "e2"));
        // A new snapshot of the same nodes keeps the refs
        assert_eq!(r.assign(entry("s", "f", 1)), "e1");
        // Navigating an iframe ends only its refs
        let c = r.assign(entry("s", "child", 3));
        r.invalidate("s", Some("child"));
        assert!(!r.map[&c].valid && r.map[&a].valid);
        // The main frame navigated: everything in the tab goes, and the same node id gets a new number
        r.invalidate_tab("T");
        assert!(!r.map[&a].valid);
        assert_eq!(r.assign(entry("s", "f", 1)), "e4");
    }

    #[test]
    fn console_text() {
        assert_eq!(remote_text(&json!({"type": "string", "value": "hi"})), "hi");
        assert_eq!(remote_text(&json!({"type": "number", "value": 3})), "3");
        assert_eq!(remote_text(&json!({"type": "object", "description": "Error: x"})), "Error: x");
    }

    #[test]
    fn default_user_agent_only_triggers_for_headless_token() {
        let clean = json!({
            "product": "Chrome/159.0.8154.108",
            "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36"
        });
        assert!(DefaultUserAgent::from_version(&clean).is_none());

        let headless_chrome = json!({
            "product": "HeadlessChrome/159.0.8154.108",
            "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/159.0.0.0 Safari/537.36"
        });
        let d = DefaultUserAgent::from_version(&headless_chrome).expect("chrome fallback");
        assert!(!d.user_agent.contains("HeadlessChrome"));
        assert!(d.user_agent.contains("Chrome/159.0.0.0"));
        assert_eq!(d.metadata["brands"][0]["brand"], "Google Chrome");
        assert_eq!(d.metadata["brands"][0]["version"], "159");
        assert_eq!(d.metadata["fullVersion"], "159.0.8154.108");

        let headless_edge = json!({
            "product": "Edg/159.0.4402.72",
            "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0"
        });
        let de = DefaultUserAgent::from_version(&headless_edge).expect("edge fallback");
        assert!(!de.user_agent.contains("HeadlessChrome"));
        assert!(de.user_agent.contains("Chrome/159.0.0.0"));
        assert!(de.user_agent.contains("Edg/159.0.0.0"));
        assert_eq!(de.metadata["brands"][0]["brand"], "Microsoft Edge");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_transport_falls_back_to_tcp_on_pipe_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-chrome.sh");
        let marker = dir.path().join("tcp-invoked");
        std::fs::write(
            &script,
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--remote-debugging-port=0\" ]; then\n    echo ok > \"$TEST_MARKER\"\n    echo \"tcp-fallback-invoked\" >&2\n    exit 2\n  fi\ndone\necho \"pipe-unsupported\" >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut opts = LaunchOptions::new(script, dir.path().join("profile"), true);
        opts.extra_args.push("--user-agent=Test/1.0".into());
        opts.env.push(("TEST_MARKER".into(), marker.to_string_lossy().into_owned()));
        let none = |_: &mut Command| {};
        let attach = |_: &Child| -> Box<dyn std::any::Any + Send + Sync> { Box::new(()) };

        let err = match Browser::launch_with_transport(opts, Hooks { prepare: &none, attach: &attach }, CdpTransport::Auto).await {
            Ok(_) => panic!("expected fake browser script to fail"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(marker.exists(), "expected Auto mode to invoke TCP fallback, err={msg}");
        assert!(msg.contains("CDP pipe launch failed"), "{msg}");
        assert!(msg.contains("pipe-unsupported"), "{msg}");
        assert!(msg.contains("tcp-fallback-invoked"), "{msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_transport_does_not_fallback_on_profile_lock() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-chrome-locked.sh");
        let marker = dir.path().join("tcp-invoked");
        std::fs::write(
            &script,
            "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"--remote-debugging-port=0\" ]; then\n    echo ok > \"$TEST_MARKER\"\n    exit 2\n  fi\ndone\necho \"ProcessSingleton: profile appears to be in use\" >&2\nexit 21\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut opts = LaunchOptions::new(script, dir.path().join("profile"), true);
        opts.extra_args.push("--user-agent=Test/1.0".into());
        opts.env.push(("TEST_MARKER".into(), marker.to_string_lossy().into_owned()));
        let none = |_: &mut Command| {};
        let attach = |_: &Child| -> Box<dyn std::any::Any + Send + Sync> { Box::new(()) };

        let err = match Browser::launch_with_transport(opts, Hooks { prepare: &none, attach: &attach }, CdpTransport::Auto).await {
            Ok(_) => panic!("expected locked profile to fail"),
            Err(e) => e,
        };
        assert!(!marker.exists(), "Auto mode must not fall back to TCP on profile lock");
        assert!(err.to_string().contains("in use by another browser process"), "{err}");
    }
}
