//! The live view people watch: a JPEG screencast of the current tab, the person's own input, and a summary of
//! where the browser is. Uses `Page.startScreencast` (every frame acked immediately, only the latest frame kept);
//! transport and rate limits belong to the host.

use crate::browser::{Browser, Dialog, Inner};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};

/// What the screencast should look like; None stops it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastConfig {
    pub max_width: u32,
    pub max_height: u32,
    /// JPEG quality, 1-100
    pub quality: u32,
}

/// One screencast frame. `metadata` is Chrome's (deviceWidth / deviceHeight are the viewport in CSS pixels)
#[derive(Debug)]
pub struct Frame {
    pub data: String,
    pub metadata: Value,
    pub tab: String,
}

/// The AI's mouse in viewport CSS pixels; `clicks` counts presses so a viewer can show each one
#[derive(Debug, Clone, PartialEq)]
pub struct Pointer {
    pub tab: String,
    pub x: f64,
    pub y: f64,
    pub clicks: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadItem {
    pub guid: String,
    pub url: String,
    pub name: String,
    pub state: String,
    pub path: Option<String>,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub updated_at: i64,
}

/// Where the browser is, for the address and status bars
#[derive(Debug, Clone, PartialEq)]
pub struct ViewState {
    pub url: String,
    pub title: String,
    pub loading: bool,
    /// (id, url, title, current)
    pub tabs: Vec<(String, String, String, bool)>,
    pub dialog: Option<Dialog>,
    /// Label of the frame the AI switched into, if any
    pub frame: Option<String>,
    /// The tool the AI is running
    pub busy: Option<String>,
    /// The AI's mouse on the current tab
    pub pointer: Option<Pointer>,
    /// Device preset in force (browser_set device or the size menu)
    pub device: Option<String>,
    /// Live-view zoom factor (1.0 = 100%)
    pub zoom: f64,
    /// Minimum effective live-view zoom allowed for the current viewport
    pub min_zoom: f64,
    /// Maximum effective live-view zoom allowed for the current viewport
    pub max_zoom: f64,
    /// Tracked CDP downloads (newest first)
    pub downloads: Vec<DownloadItem>,
}

impl PartialEq for Dialog {
    fn eq(&self, o: &Self) -> bool {
        self.kind == o.kind && self.message == o.message && self.session == o.session
    }
}

impl Inner {
    pub(crate) fn on_frame(&self, session: &str, p: &Value) {
        // Ack at once so Chrome keeps sending; slow viewers are the host's business (latest frame only)
        self.cdp.notify(Some(session), "Page.screencastFrameAck", json!({"sessionId": p["sessionId"]}));
        if !self.casting.lock().unwrap().contains_key(session) {
            return;
        }
        let data = p["data"].as_str().unwrap_or("").to_string();
        if data.is_empty() {
            return;
        }
        let st = self.state.lock().unwrap();
        let Some(tab) = st.session_tab.get(session).cloned() else { return };
        let frame = Arc::new(Frame {
            data,
            metadata: p["metadata"].clone(),
            tab: tab.clone(),
        });
        for sc in st.scopes.values() {
            if sc.cast.is_some() && sc.current.as_deref() == Some(tab.as_str()) {
                sc.frames.send_replace(Some(frame.clone()));
            }
        }
    }
}

/// Keeps independent `Page.startScreencast` streams active on every tab session watched by at least one scope
pub(crate) fn spawn_caster(inner: Weak<Inner>) {
    let Some(i) = inner.upgrade() else { return };
    let mut rx = i.version.subscribe();
    drop(i);
    tokio::spawn(async move {
        loop {
            let Some(i) = inner.upgrade() else { break };
            let want = {
                let st = i.state.lock().unwrap();
                if st.disconnected {
                    break;
                }
                let mut map: std::collections::HashMap<String, CastConfig> = std::collections::HashMap::new();
                for (scope_id, sc) in &st.scopes {
                    let Some(cfg) = &sc.cast else { continue };
                    let Some(cur_tab) = st.current_tab_in(scope_id) else { continue };
                    map.entry(cur_tab.session.clone())
                        .and_modify(|e| {
                            e.max_width = e.max_width.max(cfg.max_width);
                            e.max_height = e.max_height.max(cfg.max_height);
                            e.quality = e.quality.max(cfg.quality);
                        })
                        .or_insert_with(|| cfg.clone());
                }
                map
            };
            let have = i.casting.lock().unwrap().clone();
            if want != have {
                for (s, old_cfg) in &have {
                    if want.get(s) != Some(old_cfg) {
                        let _ = i.cdp.call(Some(s), "Page.stopScreencast", json!({})).await;
                    }
                }
                let mut active = have;
                active.retain(|s, old_cfg| want.get(s) == Some(old_cfg));
                for (s, c) in &want {
                    if active.get(s) == Some(c) {
                        continue;
                    }
                    let r = i
                        .cdp
                        .call(
                            Some(s),
                            "Page.startScreencast",
                            json!({"format": "jpeg", "quality": c.quality.clamp(1, 100), "maxWidth": c.max_width, "maxHeight": c.max_height, "everyNthFrame": 1}),
                        )
                        .await;
                    if r.is_ok() {
                        active.insert(s.clone(), c.clone());
                    }
                }
                *i.casting.lock().unwrap() = active;
            }
            drop(i);
            if rx.changed().await.is_err() {
                break;
            }
        }
    });
}

fn num(v: &Value, k: &str) -> f64 {
    v[k].as_f64().filter(|x| x.is_finite()).unwrap_or(0.0)
}

impl Browser {
    /// The latest screencast frame and every one after it for this scope
    pub fn frames(&self) -> tokio::sync::watch::Receiver<Option<Arc<Frame>>> {
        self.state().scope_mut(&self.scope).frames.subscribe()
    }

    /// Start, change or stop (None) the screencast for this scope
    pub fn set_screencast(&self, cfg: Option<CastConfig>) {
        let changed = {
            let mut st = self.state();
            let sc = st.scope_mut(&self.scope);
            let changed = sc.cast != cfg;
            sc.cast = cfg;
            changed
        };
        if changed {
            self.inner.version.send_modify(|v| *v += 1);
        }
    }

    /// Bumped on every page event, tab change and call start/end: re-read `view_state` when it moves
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.version.subscribe()
    }

    pub fn view_state(&self) -> ViewState {
        let st = self.state();
        let cur = st.current_tab_in(&self.scope);
        let sc = st.scope(&self.scope);
        let cur_tid = sc.and_then(|s| s.current.as_deref());
        let emu = sc.map(|s| &s.emulation);
        let viewport = emu.and_then(|e| e.viewport);
        let emu_zoom = emu.and_then(|e| e.zoom);
        let mut downloads: Vec<DownloadItem> = st
            .downloads
            .iter()
            .map(|d| DownloadItem {
                guid: d.guid.clone(),
                url: d.url.clone(),
                name: d.name.clone(),
                state: d.state.clone(),
                path: d.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                received_bytes: d.received_bytes,
                total_bytes: d.total_bytes,
                updated_at: d.updated_at,
            })
            .collect();
        downloads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        downloads.truncate(50);
        let (min_zoom, max_zoom) = crate::extra::effective_zoom_bounds(viewport);
        ViewState {
            url: cur.map(|t| t.url.clone()).unwrap_or_default(),
            title: cur.map(|t| t.title.clone()).unwrap_or_default(),
            loading: cur.is_some_and(|t| !t.lifecycle.contains("load") && t.url != "about:blank"),
            tabs: st
                .tabs
                .iter()
                .filter(|t| t.scope == self.scope)
                .map(|t| (t.id.clone(), t.url.clone(), t.title.clone(), cur_tid == Some(t.target_id.as_str())))
                .collect(),
            dialog: st.dialog_in(&self.scope),
            frame: cur.and_then(|t| t.frame.as_ref().map(|f| f.label.clone())),
            busy: sc.and_then(|s| s.busy.clone()),
            pointer: sc.and_then(|s| s.pointer.clone()).filter(|p| cur_tid == Some(p.tab.as_str())),
            device: emu.and_then(|e| e.device.clone()),
            zoom: crate::extra::effective_zoom_for_viewport(viewport, emu_zoom),
            min_zoom,
            max_zoom,
            downloads,
        }
    }

    /// A person's input on the live view, in viewport CSS pixels. Sent without waiting (a dialog would block the
    /// reply) and without the tool-call lock, so it never queues behind the AI. Refs it invalidates fail on the AI's
    /// next use, and the AI is told the page was touched
    pub fn human_input(&self, ev: &Value) -> Result<()> {
        let kind = ev["type"].as_str().unwrap_or("");
        if kind == "dialog" {
            let d = self.pending_dialog().ok_or_else(|| anyhow!("No pending dialog"))?;
            let mut p = json!({"accept": ev["accept"].as_bool().unwrap_or(false)});
            if let Some(t) = ev["text"].as_str() {
                p["promptText"] = json!(t);
            }
            self.cdp().notify(Some(&d.session), "Page.handleJavaScriptDialog", p);
            self.state().scope_mut(&self.scope).human = true;
            return Ok(());
        }
        let tab = self.current()?;
        let session = Some(tab.session.as_str());
        let modifiers = ev["modifiers"].as_u64().unwrap_or(0) & 0xf;
        match kind {
            "mouse" => {
                let t = match ev["event"].as_str().unwrap_or("") {
                    "down" => "mousePressed",
                    "up" => "mouseReleased",
                    "move" => "mouseMoved",
                    "wheel" => "mouseWheel",
                    e => bail!("Unknown mouse event: {e}"),
                };
                let button = match ev["button"].as_str().unwrap_or("none") {
                    b @ ("left" | "middle" | "right" | "back" | "forward") => b,
                    _ => "none",
                };
                let mut p = json!({
                    "type": t, "x": num(ev, "x"), "y": num(ev, "y"), "modifiers": modifiers,
                    "button": if t == "mouseMoved" || t == "mouseWheel" { "none" } else { button },
                    "buttons": ev["buttons"].as_u64().unwrap_or(0) & 0x1f,
                    "clickCount": ev["clickCount"].as_u64().unwrap_or(if t == "mousePressed" || t == "mouseReleased" { 1 } else { 0 }).min(3),
                });
                if t == "mouseWheel" {
                    p["deltaX"] = json!(num(ev, "deltaX").clamp(-10_000.0, 10_000.0));
                    p["deltaY"] = json!(num(ev, "deltaY").clamp(-10_000.0, 10_000.0));
                }
                self.cdp().notify(session, "Input.dispatchMouseEvent", p);
            }
            "key" => {
                let text = ev["text"].as_str().unwrap_or("");
                if text.chars().count() > 4 {
                    bail!("Key text is too long");
                }
                let up = ev["event"] == "up";
                let t = if up { "keyUp" } else if text.is_empty() { "rawKeyDown" } else { "keyDown" };
                let key_str = ev["key"].as_str().unwrap_or("");
                let code_str = ev["code"].as_str().unwrap_or("");
                let code = ev["keyCode"].as_u64().unwrap_or(0).min(255);
                let mut p = json!({
                    "type": t, "modifiers": modifiers,
                    "key": key_str, "code": code_str,
                    "windowsVirtualKeyCode": code, "nativeVirtualKeyCode": code,
                    "autoRepeat": ev["repeat"].as_bool().unwrap_or(false),
                });
                if !up && !text.is_empty() {
                    p["text"] = json!(text);
                    p["unmodifiedText"] = json!(text);
                }
                if cfg!(target_os = "macos") && !up {
                    let cmds = crate::keys::mac_editing_commands(key_str, code_str, modifiers as u32);
                    if !cmds.is_empty() {
                        p["commands"] = json!(cmds);
                    }
                }
                self.cdp().notify(session, "Input.dispatchKeyEvent", p);
            }
            // Committed IME text, pastes and mobile keyboards
            "text" => {
                let text = ev["text"].as_str().unwrap_or("");
                if text.chars().count() > 10_000 {
                    bail!("Input text is too long");
                }
                if !text.is_empty() {
                    self.cdp().notify(session, "Input.insertText", json!({"text": text}));
                }
            }
            "touch" => {
                let t = match ev["event"].as_str().unwrap_or("") {
                    "start" => "touchStart",
                    "move" => "touchMove",
                    "end" => "touchEnd",
                    "cancel" => "touchCancel",
                    e => bail!("Unknown touch event: {e}"),
                };
                let points: Vec<Value> = ev["points"].as_array().into_iter().flatten().take(5).map(|p| json!({"x": num(p, "x"), "y": num(p, "y")})).collect();
                self.cdp().notify(session, "Input.dispatchTouchEvent", json!({"type": t, "touchPoints": points, "modifiers": modifiers}));
            }
            k => bail!("Unknown input type: {k}"),
        }
        self.state().scope_mut(&self.scope).human = true;
        Ok(())
    }
}
