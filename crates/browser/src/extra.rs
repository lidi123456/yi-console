//! browser_frame, browser_diff, browser_upload, browser_set, browser_eval.

use crate::browser::{Browser, Emulation, FrameSel};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

/// The document page-level reads and evals go to: the selected frame, else the tab's main frame
pub(crate) struct Doc {
    pub session: String,
    pub context: Option<i64>,
}

impl Browser {
    pub(crate) fn doc(&self) -> Result<Doc> {
        let tab = self.current()?;
        let st = self.state();
        match &tab.frame {
            Some(f) => {
                let context = st.contexts.get(&(f.session.clone(), f.frame.clone())).copied();
                if context.is_none() && !f.own {
                    bail!("Selected frame {} no longer exists; call browser_frame with no ref to return to the main document", f.label);
                }
                Ok(Doc { session: f.session.clone(), context })
            }
            None => Ok(Doc { session: tab.session.clone(), context: None }),
        }
    }

    /// Evaluate in the selected document
    pub(crate) async fn eval_doc(&self, expr: &str) -> Result<Value> {
        let d = self.doc()?;
        let mut p = json!({"expression": expr, "returnByValue": true, "awaitPromise": true});
        if let Some(c) = d.context {
            p["contextId"] = json!(c);
        }
        let r = self.cdp().call(Some(&d.session), "Runtime.evaluate", p).await?;
        if let Some(e) = r.get("exceptionDetails") {
            bail!("{} {}", crate::browser::ERR_PAGE_SCRIPT, e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or(""));
        }
        Ok(r["result"]["value"].clone())
    }

    /// browser_frame: into the iframe of a ref, or back to the main document
    pub async fn frame(&self, r: Option<&str>) -> Result<String> {
        self.no_dialog()?;
        let tab = self.current()?;
        let Some(r) = r else {
            if let Some(t) = self.state().tabs.iter_mut().find(|t| t.target_id == tab.target_id) {
                t.frame = None;
            }
            self.inner.version.send_modify(|v| *v += 1);
            return Ok("Returned to main document".into());
        };
        let r = r.trim().trim_start_matches('@');
        let entry = self.state().refs.map.get(r).cloned().ok_or_else(|| anyhow!("Unknown ref {r}; run browser_snapshot first"))?;
        if entry.role != "Iframe" {
            bail!("{r} is not an iframe (role is {})", entry.role);
        }
        if !entry.valid || entry.tab != tab.target_id {
            bail!("Ref {r} {}; run browser_snapshot again", crate::browser::ERR_STALE_REF);
        }
        let (session, frame, own) = self.child_frame(&entry.session, entry.backend).await.ok_or_else(|| anyhow!("Could not access document inside {r}"))?;
        let label = if entry.name.is_empty() { r.to_string() } else { format!("{r} \"{}\"", crate::clip(&entry.name, 60)) };
        if let Some(t) = self.state().tabs.iter_mut().find(|t| t.target_id == tab.target_id) {
            t.frame = Some(FrameSel { session, frame, own, label: label.clone() });
        }
        self.inner.version.send_modify(|v| *v += 1);
        let url = self.eval_doc("location.href").await.ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        Ok(format!("Switched to frame {label}: {url}\nbrowser_snapshot, browser_get, and browser_eval now target this frame; call browser_frame with no ref to return to the main document"))
    }

    /// browser_upload: set files on an `<input type=file>`. Paths are checked by the host
    pub async fn upload(&self, r: &str, files: &[PathBuf]) -> Result<String> {
        self.no_dialog()?;
        if files.is_empty() {
            bail!("No files specified for upload");
        }
        for f in files {
            if !f.is_file() {
                bail!("File not found: {}", f.display());
            }
        }
        let t = self.resolve(r).await?;
        let kind = self.call_on(&t.session, &t.object, "function(){return this.tagName==='INPUT'&&this.type==='file'?(this.multiple?'multi':'one'):'no'}", vec![]).await?;
        match kind.as_str() {
            Some("no") | None => bail!("{} is not a file input (<input type=file>)", t.r),
            Some("one") if files.len() > 1 => bail!("{} accepts only a single file", t.r),
            _ => {}
        }
        let list: Vec<String> = files.iter().map(|f| f.to_string_lossy().into_owned()).collect();
        self.cdp().call(Some(&t.session), "DOM.setFileInputFiles", json!({"files": list, "objectId": t.object})).await?;
        Ok(format!("Selected {} file(s) on {}", files.len(), t.r))
    }

    /// browser_set: viewport and device, media features, network, locale, timezone, geolocation, permissions,
    /// headers and HTTP credentials. Kept for tabs opened later
    pub async fn set(&self, a: &Value) -> Result<String> {
        let mut e = self.state().scope_mut(&self.scope).emulation.clone();
        let mut done = vec![];
        let had_ua = e.user_agent.is_some();
        let reset = a["reset"].as_bool().unwrap_or(false);
        if reset {
            e = Emulation { reset: true, ..Default::default() };
            {
                let mut st = self.state();
                let sc = st.scope_mut(&self.scope);
                sc.scoped_headers.clear();
                sc.credentials.clear();
            }
            let _ = self.cdp().call(None, "Browser.resetPermissions", json!({})).await;
            self.inner.sync_fetch_for_scope(&self.scope).await?;
            done.push("reset to defaults (viewport, device, media, network, locale, timezone, geolocation, permissions, headers, credentials)".to_string());
        }
        if let Some(d) = a["device"].as_str().filter(|d| !d.is_empty()) {
            let (w, h, scale, ua) = device(d).ok_or_else(|| anyhow!("Unknown device {d}; available: {}", DEVICES.iter().map(|d| d.0).collect::<Vec<_>>().join(", ")))?;
            e.viewport = Some((w, h));
            e.scale = Some(scale);
            let phone = !ua.is_empty();
            e.mobile = phone;
            e.touch = phone;
            e.user_agent = if phone { Some(ua.to_string()) } else { None };
            e.device = Some(device_name(d).to_string());
            done.push(format!("device {d} ({w}×{h}, scale {scale}; reload open pages for full device emulation)"));
        }
        match (a["width"].as_u64(), a["height"].as_u64()) {
            (Some(w), Some(h)) => {
                if !(200..=3840).contains(&w) || !(200..=2160).contains(&h) {
                    bail!("Viewport width must be between 200 and 3840 and height between 200 and 2160");
                }
                e.viewport = Some((w as u32, h as u32));
                if a["device"].as_str().is_none_or(|d| d.is_empty()) {
                    e.device = None;
                }
                done.push(format!("viewport {w}×{h}"));
            }
            (None, None) => {}
            _ => bail!("width and height must be set together"),
        }
        if let Some(f) = a["scale"].as_f64() {
            if !(0.5..=4.0).contains(&f) {
                bail!("scale must be between 0.5 and 4");
            }
            e.scale = Some(f);
            done.push(format!("scale {f}"));
        }
        if let Some(m) = a["mobile"].as_bool() {
            e.mobile = m;
            e.touch = m;
            done.push(if m { "mobile layout and touch".into() } else { "desktop layout".into() });
        }
        if (e.scale.is_some() || e.mobile) && e.viewport.is_none() {
            e.viewport = Some(crate::launch::DEFAULT_VIEWPORT);
        }
        if let Some(u) = a["userAgent"].as_str() {
            e.user_agent = Some(u.to_string()).filter(|u| !u.is_empty());
            done.push("User-Agent".into());
        }
        if let Some(c) = a["colorScheme"].as_str() {
            if !matches!(c, "light" | "dark" | "no-preference") {
                bail!("colorScheme must be light, dark, or no-preference");
            }
            e.color = Some(c.to_string());
            done.push(format!("colorScheme {c}"));
        }
        if let Some(m) = a["reducedMotion"].as_str() {
            if !matches!(m, "reduce" | "no-preference") {
                bail!("reducedMotion must be reduce or no-preference");
            }
            e.reduced_motion = Some(m.to_string());
            done.push(format!("reducedMotion {m}"));
        }
        if let Some(o) = a["offline"].as_bool() {
            e.offline = o;
            done.push(if o { "offline".to_string() } else { "online".to_string() });
        }
        match &a["throttle"] {
            Value::Null => {}
            Value::String(p) => {
                e.throttle = match p.as_str() {
                    "slow3g" => Some((400.0, 400.0, 400.0)),
                    "fast3g" => Some((150.0, 1600.0, 750.0)),
                    "4g" => Some((40.0, 9000.0, 9000.0)),
                    "off" | "none" => None,
                    other => bail!("throttle preset must be slow3g, fast3g, 4g, or off (got {other})"),
                };
                done.push(format!("throttle {p}"));
            }
            v => {
                let n = |k: &str| v[k].as_f64();
                e.throttle = Some((n("latency").unwrap_or(0.0).clamp(0.0, 10_000.0), n("downloadKbps").unwrap_or(-1.0), n("uploadKbps").unwrap_or(-1.0)));
                done.push("custom throttle".into());
            }
        }
        if let Some(l) = a["locale"].as_str() {
            if !l.is_empty() && !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                bail!("locale should be formatted like en-US or zh-CN");
            }
            e.locale = Some(l.to_string()).filter(|l| !l.is_empty());
            done.push(format!("locale {l}"));
        }
        if let Some(t) = a["timezone"].as_str() {
            e.timezone = Some(t.to_string()).filter(|t| !t.is_empty());
            done.push(format!("timezone {t}"));
        }
        if let Some(g) = a["geolocation"].as_object() {
            let lat = g.get("latitude").and_then(Value::as_f64).ok_or_else(|| anyhow!("geolocation requires latitude"))?;
            let lon = g.get("longitude").and_then(Value::as_f64).ok_or_else(|| anyhow!("geolocation requires longitude"))?;
            if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                bail!("Latitude or longitude out of range");
            }
            e.geolocation = Some((lat, lon, g.get("accuracy").and_then(Value::as_f64).unwrap_or(50.0)));
            // Reading it needs the permission too
            let _ = self.cdp().call(None, "Browser.grantPermissions", json!({"permissions": ["geolocation"]})).await;
            done.push(format!("geolocation {lat},{lon}"));
        }
        if let Some(list) = a["permissions"].as_array() {
            let p: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
            let r = self.cdp().call(None, "Browser.grantPermissions", json!({"permissions": p})).await;
            r.map_err(|e| anyhow!("Failed to grant permissions (e.g. geolocation, notifications, clipboardReadWrite, camera, microphone): {e}"))?;
            done.push(format!("permissions {}", p.join(", ")));
        }
        if let Some(h) = a["headers"].as_object() {
            let headers: Vec<(String, String)> = h.iter().map(|(k, v)| (k.clone(), v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect();
            if headers.iter().any(|(k, v)| k.is_empty() || k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n'])) {
                bail!("headers contain an invalid name or value");
            }
            match a["headersOrigin"].as_str().filter(|o| !o.is_empty()) {
                Some(o) => {
                    let origin = crate::tools::origin(o.trim_end_matches('/'));
                    {
                        let mut st = self.state();
                        let sc = st.scope_mut(&self.scope);
                        sc.scoped_headers.retain(|s| !s.origin.eq_ignore_ascii_case(&origin));
                        if !headers.is_empty() {
                            sc.scoped_headers.push(crate::net::ScopedHeaders { origin: origin.clone(), headers: headers.clone() });
                        }
                    }
                    self.inner.sync_fetch_for_scope(&self.scope).await?;
                    done.push(format!("headers for {origin}: {}", headers.iter().map(|h| h.0.as_str()).collect::<Vec<_>>().join(", ")));
                }
                None => {
                    e.headers = headers.clone();
                    done.push(format!("headers for all requests: {}", headers.iter().map(|h| h.0.as_str()).collect::<Vec<_>>().join(", ")));
                }
            }
        }
        if let Some(c) = a["credentials"].as_object() {
            let user = c.get("username").and_then(Value::as_str).unwrap_or("").to_string();
            let origin = c.get("origin").and_then(Value::as_str).filter(|o| !o.is_empty()).map(|o| crate::tools::origin(o.trim_end_matches('/')));
            {
                let mut st = self.state();
                let sc = st.scope_mut(&self.scope);
                sc.credentials.retain(|x| x.origin != origin);
                if !user.is_empty() {
                    sc.credentials.push(crate::net::Credentials { origin: origin.clone(), username: user, password: c.get("password").and_then(Value::as_str).unwrap_or("").to_string() });
                }
            }
            self.inner.sync_fetch_for_scope(&self.scope).await?;
            done.push(format!("HTTP credentials ({})", origin.as_deref().unwrap_or("all origins")));
        }
        if done.is_empty() {
            bail!("browser_set received no settings to apply");
        }
        if had_ua && e.user_agent.is_none() {
            e.reset_ua = true;
        }
        self.commit_emulation(e).await?;
        Ok(format!("Updated: {}", done.join(", ")))
    }

    async fn commit_emulation(&self, e: Emulation) -> Result<()> {
        self.state().scope_mut(&self.scope).emulation = e.clone();
        let tabs: Vec<String> = self
            .state()
            .tabs
            .iter()
            .filter(|t| t.scope == self.scope)
            .map(|t| t.session.clone())
            .collect();
        for s in tabs {
            self.apply_emulation(&s, &e).await?;
        }
        let mut st = self.state();
        let emu = &mut st.scope_mut(&self.scope).emulation;
        emu.reset = false;
        emu.reset_ua = false;
        emu.reset_metrics = false;
        Ok(())
    }

    /// A person's page size from the live view's size menu: a size (fit to the panel, a ratio, custom), a device
    /// preset, or neither for the default window size. Other settings stay. Takes the tool lock, so it waits for
    /// the AI's current step; returns the text for the AI's next result
    pub async fn set_view_size(&self, size: Option<(u32, u32)>, device: Option<&str>) -> Result<String> {
        let _op = self.op.lock().await;
        let mut e = self.state().scope_mut(&self.scope).emulation.clone();
        let had_ua = e.user_agent.is_some();
        let what = if let Some(d) = device {
            let (w, h, scale, ua) = self::device(d).ok_or_else(|| anyhow!("Unknown device: {d}"))?;
            let phone = !ua.is_empty();
            e.viewport = Some((w, h));
            e.scale = Some(scale);
            e.mobile = phone;
            e.touch = phone;
            e.user_agent = phone.then(|| ua.to_string());
            e.device = Some(device_name(d).to_string());
            format!("device {} ({w}×{h})", device_name(d))
        } else {
            e.scale = None;
            e.mobile = false;
            e.touch = false;
            e.user_agent = None;
            e.device = None;
            e.reset_metrics = true;
            match size {
                Some((w, h)) => {
                    let (w, h) = (w.clamp(200, 3840), h.clamp(200, 2160));
                    e.viewport = Some((w, h));
                    format!("{w}×{h}")
                }
                None => {
                    e.viewport = None;
                    "default size".to_string()
                }
            }
        };
        if had_ua && e.user_agent.is_none() {
            e.reset_ua = true;
        }
        self.commit_emulation(e).await?;
        self.inner.bump();
        Ok(format!("User resized the AI browser viewport to {what}; layout and element positions may have changed — run browser_snapshot before continuing"))
    }

    /// A person's zoom level from the live view (`0.25..=3.0`); adjusts CSS viewport and DPR together.
    pub async fn set_view_zoom(&self, zoom: f64) -> Result<String> {
        let _op = self.op.lock().await;
        let clamped = if zoom.is_finite() { zoom.clamp(0.25, 3.0) } else { 1.0 };
        let mut e = self.state().scope_mut(&self.scope).emulation.clone();
        let effective = effective_zoom_for_viewport(e.viewport, Some(clamped));
        e.zoom = if (effective - 1.0).abs() < 0.005 { None } else { Some(effective) };
        e.reset_metrics = e.zoom.is_none() && e.viewport.is_none();
        self.commit_emulation(e).await?;
        self.inner.bump();
        let pct = (effective * 100.0).round() as u32;
        Ok(format!("User changed the AI browser page zoom to {pct}%"))
    }

    /// browser_cookies: get / set / delete / clear (httpOnly ones too, which page scripts can't see)
    pub async fn cookies(&self, a: &Value) -> Result<(String, bool)> {
        self.no_dialog()?;
        let tab = self.current()?;
        let url = a["url"].as_str().filter(|u| !u.is_empty()).map(String::from).unwrap_or_else(|| tab.url.clone());
        let name = a["name"].as_str().unwrap_or("");
        match a["action"].as_str().unwrap_or("get") {
            "get" => {
                let r = if a["all"].as_bool() == Some(true) {
                    self.cdp().call(None, "Storage.getCookies", json!({})).await?
                } else {
                    self.cdp().call(Some(&tab.session), "Network.getCookies", json!({"urls": [url]})).await?
                };
                let list: Vec<String> = r["cookies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| name.is_empty() || c["name"] == name)
                    .map(|c| {
                        let mut f = vec![format!("{}={}", c["name"].as_str().unwrap_or(""), crate::clip(c["value"].as_str().unwrap_or(""), 300))];
                        f.push(format!("domain={}", c["domain"].as_str().unwrap_or("")));
                        f.push(format!("path={}", c["path"].as_str().unwrap_or("/")));
                        for (k, l) in [("httpOnly", "httpOnly"), ("secure", "secure")] {
                            if c[k] == json!(true) {
                                f.push(l.into());
                            }
                        }
                        if let Some(s) = c["sameSite"].as_str() {
                            f.push(format!("sameSite={s}"));
                        }
                        match c["expires"].as_f64() {
                            Some(t) if t > 0.0 => f.push(format!("expires={}", t as i64)),
                            _ => f.push("session".into()),
                        }
                        f.join("; ")
                    })
                    .collect();
                Ok((if list.is_empty() { "(no cookies)".into() } else { list.join("\n") }, true))
            }
            "set" => {
                if name.is_empty() {
                    bail!("set requires name");
                }
                let raw = RawCookie {
                    name: name.to_string(),
                    value: a["value"].as_str().unwrap_or("").to_string(),
                    domain: a["domain"].as_str().unwrap_or("").to_string(),
                    path: a["path"].as_str().unwrap_or("/").to_string(),
                    expires: a["expires"].as_f64(),
                    http_only: a["httpOnly"].as_bool().unwrap_or(false),
                    secure: a["secure"].as_bool().unwrap_or(false),
                    same_site: a["sameSite"].as_str().map(str::to_string),
                    partition_key: a.get("partitionKey").filter(|v| !v.is_null()).cloned(),
                };
                let fallback = url.starts_with("http").then_some(url.as_str());
                let p = cdp_cookie_param(&raw, fallback).map_err(|e| {
                    if raw.domain.trim().is_empty() && fallback.is_none() {
                        anyhow!("Current page is not http(s); specify url or domain for the cookie")
                    } else {
                        e
                    }
                })?;
                let r = self.cdp().call(Some(&tab.session), "Network.setCookie", p).await?;
                if r["success"] == json!(false) {
                    bail!("Browser rejected this cookie (check domain, secure, and note sameSite=None requires secure)");
                }
                Ok((format!("Set cookie {name}"), false))
            }
            "delete" => {
                if name.is_empty() {
                    bail!("delete requires name");
                }
                let mut p = json!({"name": name});
                match a["domain"].as_str().filter(|d| !d.is_empty()) {
                    Some(d) => p["domain"] = json!(d),
                    None => p["url"] = json!(url),
                }
                if let Some(path) = a["path"].as_str() {
                    p["path"] = json!(path);
                }
                self.cdp().call(Some(&tab.session), "Network.deleteCookies", p).await?;
                Ok((format!("Deleted cookie {name}"), false))
            }
            "clear" => {
                self.cdp().call(Some(&tab.session), "Network.clearBrowserCookies", json!({})).await?;
                Ok(("Cleared all browser cookies".into(), false))
            }
            other => bail!("Unknown action: {other}"),
        }
    }

    /// browser_storage: localStorage / sessionStorage of the selected document
    pub async fn storage(&self, a: &Value) -> Result<(String, bool)> {
        self.no_dialog()?;
        let area = match a["kind"].as_str().unwrap_or("local") {
            "local" => "localStorage",
            "session" => "sessionStorage",
            other => bail!("kind must be local or session (got {other})"),
        };
        let key = serde_json::to_string(a["key"].as_str().unwrap_or(""))?;
        let value = serde_json::to_string(a["value"].as_str().unwrap_or(""))?;
        let action = a["action"].as_str().unwrap_or("get");
        let expr = match action {
            "get" if a["key"].as_str().is_some_and(|k| !k.is_empty()) => format!("{area}.getItem({key})"),
            "get" => format!("Object.fromEntries(Object.keys({area}).slice(0,200).map(k=>[k,String({area}.getItem(k)).slice(0,500)]))"),
            "set" if a["key"].as_str().is_some_and(|k| !k.is_empty()) => format!("({area}.setItem({key},{value}),true)"),
            "remove" if a["key"].as_str().is_some_and(|k| !k.is_empty()) => format!("({area}.removeItem({key}),true)"),
            "clear" => format!("({area}.clear(),true)"),
            "set" | "remove" => bail!("{action} requires key"),
            other => bail!("Unknown action: {other}"),
        };
        let v = self.eval_doc(&expr).await.map_err(|e| anyhow!("Failed to access {area} (about:blank and some sandboxed pages have no storage): {e}"))?;
        Ok(match action {
            "get" => (
                match v {
                    Value::Null => "(key not found)".into(),
                    Value::String(s) => s,
                    Value::Object(m) if m.is_empty() => format!("({area} is empty)"),
                    v => serde_json::to_string_pretty(&v)?,
                },
                true,
            ),
            "set" => (format!("Set {area} key {}", a["key"].as_str().unwrap_or("")), false),
            "remove" => (format!("Removed {area} key {}", a["key"].as_str().unwrap_or("")), false),
            _ => (format!("Cleared {area}"), false),
        })
    }

    pub(crate) async fn apply_emulation(&self, session: &str, e: &Emulation) -> Result<()> {
        apply_emulation(self.cdp(), session, e, self.inner.default_ua.as_ref()).await
    }

    /// browser_eval: an expression (or async function body result) in the selected document, as JSON
    pub async fn eval_tool(&self, expr: &str) -> Result<String> {
        self.no_dialog()?;
        if expr.len() > 100_000 {
            bail!("Script expression is too long");
        }
        let v = self.eval_doc(expr).await?;
        Ok(match v {
            Value::Null => "null".into(),
            v => serde_json::to_string_pretty(&v)?,
        })
    }
}

/// Device presets for browser_set device: (name, width, height, scale, user agent; empty = desktop)
const DEVICES: &[(&str, u32, u32, f64, &str)] = &[
    ("iPhone 15", 393, 852, 3.0, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1"),
    ("iPhone SE", 375, 667, 2.0, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1"),
    ("Pixel 8", 412, 915, 2.625, "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36"),
    ("Galaxy S23", 360, 780, 3.0, "Mozilla/5.0 (Linux; Android 14; SM-S911B) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36"),
    ("iPad", 820, 1180, 2.0, "Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1"),
    ("Desktop", 1280, 800, 1.0, ""),
    ("Desktop HD", 1920, 1080, 1.0, ""),
];

pub fn device(name: &str) -> Option<(u32, u32, f64, &'static str)> {
    let n = name.trim().to_ascii_lowercase().replace(['_', '-'], " ");
    DEVICES.iter().find(|d| d.0.to_ascii_lowercase() == n).map(|d| (d.1, d.2, d.3, d.4))
}

/// The preset's own spelling of a device name
fn device_name(name: &str) -> &'static str {
    let n = name.trim().to_ascii_lowercase().replace(['_', '-'], " ");
    DEVICES.iter().find(|d| d.0.to_ascii_lowercase() == n).map(|d| d.0).unwrap_or("")
}

const MIN_ZOOM_DIM: f64 = 64.0;
const MAX_ZOOM_DIM: f64 = 8192.0;

pub(crate) fn effective_zoom_bounds(viewport: Option<(u32, u32)>) -> (f64, f64) {
    let (bw, bh) = viewport.unwrap_or(crate::launch::DEFAULT_VIEWPORT);
    let min_z = (((bw as f64 / MAX_ZOOM_DIM).max(bh as f64 / MAX_ZOOM_DIM) * 100.0).ceil() / 100.0).max(0.25);
    let max_z = (((bw as f64 / MIN_ZOOM_DIM).min(bh as f64 / MIN_ZOOM_DIM) * 100.0).floor() / 100.0).min(3.0);
    (min_z, max_z.max(min_z))
}

pub(crate) fn effective_zoom_for_viewport(viewport: Option<(u32, u32)>, zoom: Option<f64>) -> f64 {
    let Some(raw) = zoom.filter(|v| v.is_finite()) else {
        return 1.0;
    };
    let (min_z, max_z) = effective_zoom_bounds(viewport);
    raw.clamp(min_z, max_z)
}

pub(crate) fn effective_zoom_metrics(
    viewport: Option<(u32, u32)>,
    scale: Option<f64>,
    zoom: Option<f64>,
) -> Option<(u32, u32, f64)> {
    let z = effective_zoom_for_viewport(viewport, zoom);
    let zoomed = (z - 1.0).abs() > 0.001;
    if viewport.is_none() && !zoomed {
        return None;
    }
    let (bw, bh) = viewport.unwrap_or(crate::launch::DEFAULT_VIEWPORT);
    let w = ((bw as f64 / z).round() as u32).clamp(MIN_ZOOM_DIM as u32, MAX_ZOOM_DIM as u32);
    let h = ((bh as f64 / z).round() as u32).clamp(MIN_ZOOM_DIM as u32, MAX_ZOOM_DIM as u32);
    let dpr = if zoomed {
        (scale.unwrap_or(1.0) * z).clamp(0.125, 4.0)
    } else {
        scale.unwrap_or(0.0)
    };
    Some((w, h, dpr))
}

pub(crate) async fn apply_emulation(
    cdp: &crate::cdp::Cdp,
    session: &str,
    e: &Emulation,
    default_ua: Option<&crate::browser::DefaultUserAgent>,
) -> Result<()> {
    let s = Some(session);
    let metrics = effective_zoom_metrics(e.viewport, e.scale, e.zoom);
    if let Some((w, h, dpr)) = metrics {
        cdp.call(
            s,
            "Emulation.setDeviceMetricsOverride",
            json!({"width": w, "height": h, "deviceScaleFactor": dpr, "mobile": e.mobile}),
        )
        .await?;
    }
    if e.touch || e.reset || e.reset_metrics {
        let _ = cdp.call(s, "Emulation.setTouchEmulationEnabled", json!({"enabled": e.touch, "maxTouchPoints": if e.touch { 5 } else { 1 }})).await;
    }
    match &e.user_agent {
        Some(ua) => {
            cdp.call(s, "Emulation.setUserAgentOverride", json!({"userAgent": ua})).await?;
        }
        None if e.reset || e.reset_ua => match default_ua {
            Some(d) => {
                cdp.call(s, "Emulation.setUserAgentOverride", d.override_params()).await?;
            }
            None => {
                // Empty userAgent clears the per-session override and restores the browser's
                // native User-Agent and Sec-CH-UA / navigator.userAgentData client hints
                cdp.call(s, "Emulation.setUserAgentOverride", json!({"userAgent": ""})).await?;
            }
        },
        None => {}
    }
    let mut media = vec![];
    if let Some(c) = &e.color {
        media.push(json!({"name": "prefers-color-scheme", "value": c}));
    }
    if let Some(m) = &e.reduced_motion {
        media.push(json!({"name": "prefers-reduced-motion", "value": m}));
    }
    if !media.is_empty() || e.reset {
        cdp.call(s, "Emulation.setEmulatedMedia", json!({"features": media})).await?;
    }
    if e.offline || e.throttle.is_some() || e.reset {
        let (lat, down, up) = e.throttle.unwrap_or((0.0, -1.0, -1.0));
        let bytes = |kbps: f64| if kbps < 0.0 { -1.0 } else { kbps * 1000.0 / 8.0 };
        cdp.call(s, "Network.emulateNetworkConditions", json!({"offline": e.offline, "latency": lat, "downloadThroughput": bytes(down), "uploadThroughput": bytes(up)})).await?;
    }
    if e.locale.is_some() || e.reset {
        // Fails when another override is active for the same target; harmless
        let _ = cdp.call(s, "Emulation.setLocaleOverride", match &e.locale { Some(l) => json!({"locale": l}), None => json!({}) }).await;
    }
    if let Some(t) = &e.timezone {
        cdp.call(s, "Emulation.setTimezoneOverride", json!({"timezoneId": t})).await.map_err(|_| anyhow!("Invalid timezone {t} (expected e.g. Asia/Shanghai, America/New_York)"))?;
    } else if e.reset {
        let _ = cdp.call(s, "Emulation.setTimezoneOverride", json!({"timezoneId": ""})).await;
    }
    match e.geolocation {
        Some((lat, lon, acc)) => {
            cdp.call(s, "Emulation.setGeolocationOverride", json!({"latitude": lat, "longitude": lon, "accuracy": acc})).await?;
        }
        None if e.reset => {
            let _ = cdp.call(s, "Emulation.clearGeolocationOverride", json!({})).await;
        }
        None => {}
    }
    if !e.headers.is_empty() || e.reset {
        let h: serde_json::Map<String, Value> = e.headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        cdp.call(s, "Network.setExtraHTTPHeaders", json!({"headers": h})).await?;
    }
    if metrics.is_none() && (e.reset || e.reset_metrics) {
        cdp.call(s, "Emulation.clearDeviceMetricsOverride", json!({})).await?;
    }
    Ok(())
}

/// Raw structured cookie returned or accepted by [`Browser`] helpers (used by persistent browser sessions & migration).
#[derive(Debug, Clone, PartialEq)]
pub struct RawCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: Option<f64>,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<String>,
    pub partition_key: Option<Value>,
}

fn normalize_same_site(s: Option<&str>) -> Option<&'static str> {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("strict") => Some("Strict"),
        Some("lax") => Some("Lax"),
        Some("none") => Some("None"),
        _ => None,
    }
}

fn raw_cookie_from_cdp(c: &Value) -> Option<RawCookie> {
    let name = c["name"].as_str()?.to_string();
    if name.is_empty() {
        return None;
    }
    let expires = c["expires"].as_f64().filter(|t| *t > 0.0);
    let partition_key = c.get("partitionKey").filter(|v| !v.is_null()).cloned();
    Some(RawCookie {
        name,
        value: c["value"].as_str().unwrap_or("").to_string(),
        domain: c["domain"].as_str().unwrap_or("").to_string(),
        path: c["path"].as_str().filter(|p| !p.is_empty()).unwrap_or("/").to_string(),
        expires,
        http_only: c["httpOnly"].as_bool().unwrap_or(false),
        secure: c["secure"].as_bool().unwrap_or(false),
        same_site: normalize_same_site(c["sameSite"].as_str()).map(str::to_string),
        partition_key,
    })
}

fn url_host_literal(host: &str) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn synthesize_cookie_url(host: &str, secure: bool) -> String {
    let scheme = if secure { "https" } else { "http" };
    format!("{scheme}://{}/", url_host_literal(host))
}

fn cdp_cookie_param(c: &RawCookie, fallback_url: Option<&str>) -> Result<Value> {
    let name = c.name.trim();
    if name.is_empty() {
        bail!("Cookie name cannot be empty");
    }
    let is_host_prefix = name.starts_with("__Host-");
    let is_secure_prefix = name.starts_with("__Secure-");
    let has_partition_key = c.partition_key.as_ref().is_some_and(|v| !v.is_null());
    let same_site = normalize_same_site(c.same_site.as_deref());
    // Both CDP and WebView2 reject SameSite=None unless Secure is set;
    // __Host-, __Secure-, and CHIPS partitioned cookies also strictly require Secure.
    let secure = c.secure || same_site == Some("None") || is_host_prefix || is_secure_prefix || has_partition_key;
    let path = if is_host_prefix {
        "/"
    } else if c.path.is_empty() {
        "/"
    } else {
        c.path.as_str()
    };
    let mut p = json!({
        "name": name,
        "value": c.value,
        "path": path,
        "httpOnly": c.http_only,
        "secure": secure,
    });
    let domain = c.domain.trim();
    if !domain.is_empty() {
        if is_host_prefix || !domain.starts_with('.') {
            // Host-only cookies (and all `__Host-` prefixed cookies):
            // Chromium's CDP `Network.setCookie` / `Storage.setCookies` treats any explicit `domain`
            // field as a domain-scoped cookie and strictly rejects `__Host-` cookies if `domain` is set.
            // Supplying `url` without `domain` creates a true host-only cookie on that exact host.
            let bare_host = domain.trim_start_matches('.');
            if bare_host.is_empty() {
                bail!("Cookie {} has an invalid domain", c.name);
            }
            p["url"] = json!(synthesize_cookie_url(bare_host, secure));
        } else {
            // Domain cookie (leading dot, e.g. `.example.com`): matches the domain and its subdomains.
            p["domain"] = json!(domain);
        }
    } else if let Some(u) = fallback_url.filter(|u| u.starts_with("http://") || u.starts_with("https://")) {
        p["url"] = json!(u);
    } else {
        bail!("Cookie {} is missing a domain or valid URL", c.name);
    }
    if let Some(s) = same_site {
        p["sameSite"] = json!(s);
    }
    if let Some(exp) = c.expires.filter(|t| *t > 0.0) {
        p["expires"] = json!(exp);
    }
    if let Some(pk) = c.partition_key.as_ref().filter(|v| !v.is_null()) {
        p["partitionKey"] = pk.clone();
    }
    Ok(p)
}

impl Browser {
    /// List structured cookies from CDP (`all: true` queries browser-wide storage; otherwise queries `url` or current tab).
    pub async fn cookies_list_raw(&self, url: Option<&str>, all: bool) -> Result<Vec<RawCookie>> {
        let r = if all {
            self.cdp().call(None, "Storage.getCookies", json!({})).await?
        } else {
            let tab = self.current_raw()?;
            let target_url = url.filter(|u| !u.is_empty()).unwrap_or(&tab.url);
            if target_url.starts_with("http://") || target_url.starts_with("https://") {
                self.cdp().call(Some(&tab.session), "Network.getCookies", json!({"urls": [target_url]})).await?
            } else {
                json!({"cookies": []})
            }
        };
        Ok(r["cookies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(raw_cookie_from_cdp)
            .collect())
    }

    /// Set or update one cookie via CDP.
    pub async fn cookie_set_raw(&self, c: &RawCookie, fallback_url: Option<&str>) -> Result<()> {
        let tab_info = self.any_tab_raw().ok();
        let tab_url = tab_info.as_ref().map(|t| t.url.as_str());
        let p = cdp_cookie_param(c, fallback_url.or(tab_url))?;
        if let Some(tab) = tab_info {
            let r = self.cdp().call(Some(&tab.session), "Network.setCookie", p).await?;
            if r["success"] == json!(false) {
                bail!("Browser rejected this cookie (check domain, secure, and sameSite settings)");
            }
        } else {
            self.cdp().call(None, "Storage.setCookies", json!({"cookies": [p]})).await?;
        }
        Ok(())
    }

    /// Best-effort batch import of cookies into CDP (skips already-expired or invalid entries).
    pub async fn cookies_import_raw(&self, cookies: &[RawCookie]) -> Result<(usize, usize)> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut imported = 0usize;
        let mut skipped = 0usize;
        for c in cookies {
            if c.expires.is_some_and(|t| t > 0.0 && t < now) {
                skipped += 1;
                continue;
            }
            if self.cookie_set_raw(c, None).await.is_ok() {
                imported += 1;
            } else {
                skipped += 1;
            }
        }
        Ok((imported, skipped))
    }

    /// Delete one cookie via CDP.
    pub async fn cookie_delete_raw(
        &self,
        name: &str,
        domain: Option<&str>,
        path: Option<&str>,
        url: Option<&str>,
        partition_key: Option<&Value>,
    ) -> Result<()> {
        if name.trim().is_empty() {
            bail!("Missing cookie name");
        }
        let tab = self.any_tab_raw()?;
        let mut p = json!({"name": name});
        if let Some(d) = domain.filter(|d| !d.trim().is_empty()) {
            p["domain"] = json!(d.trim());
        } else {
            let target_url = url.filter(|u| !u.is_empty()).unwrap_or(&tab.url);
            p["url"] = json!(target_url);
        }
        if let Some(path) = path.filter(|s| !s.is_empty()) {
            p["path"] = json!(path);
        }
        if let Some(pk) = partition_key.filter(|v| !v.is_null()) {
            p["partitionKey"] = pk.clone();
        }
        self.cdp().call(Some(&tab.session), "Network.deleteCookies", p).await?;
        Ok(())
    }

    /// Clear browser cookies and/or HTTP cache via CDP.
    pub async fn clear_data_raw(&self, cookies: bool, cache: bool) -> Result<()> {
        let tab = self.any_tab_raw()?;
        if cookies {
            self.cdp().call(Some(&tab.session), "Network.clearBrowserCookies", json!({})).await?;
        }
        if cache {
            self.cdp().call(Some(&tab.session), "Network.clearBrowserCache", json!({})).await?;
        }
        Ok(())
    }

    /// Toggle an unobtrusive Design Mode hover highlight overlay inside the active page.
    pub async fn inspect_toggle(&self, enabled: bool) -> Result<Value> {
        let tab = self.current_raw()?;
        if !enabled {
            let cleanup = r#"(function(){
                if (window.__yiDesignModeCleanup) { try { window.__yiDesignModeCleanup(); } catch(_){} delete window.__yiDesignModeCleanup; }
                const el = document.getElementById('__yi_design_overlay');
                if (el) el.remove();
                return true;
            })()"#;
            let _ = self.cdp().call(Some(&tab.session), "Runtime.evaluate", json!({
                "expression": cleanup,
                "returnByValue": true
            })).await;
            return Ok(json!({ "enabled": false }));
        }
        let setup = r#"(function(){
            if (window.__yiDesignModeCleanup) { try { window.__yiDesignModeCleanup(); } catch(_){} }
            const box = document.createElement('div');
            box.id = '__yi_design_overlay';
            box.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;border:2px solid #2563eb;background:rgba(37,99,235,0.10);border-radius:3px;display:none;box-sizing:border-box;transition:all 40ms linear;';
            const tip = document.createElement('div');
            tip.style.cssText = 'position:absolute;left:0;top:-22px;background:#1e293b;color:#f8fafc;font:11px/1.3 ui-monospace,monospace;padding:2px 6px;border-radius:4px;white-space:nowrap;box-shadow:0 2px 8px rgba(0,0,0,.25);';
            box.appendChild(tip);
            (document.documentElement || document.body).appendChild(box);
            const onMove = (ev) => {
                const el = document.elementFromPoint(ev.clientX, ev.clientY);
                if (!el || el === box || box.contains(el)) { box.style.display = 'none'; return; }
                const r = el.getBoundingClientRect();
                box.style.display = 'block';
                box.style.left = r.left + 'px';
                box.style.top = r.top + 'px';
                box.style.width = Math.max(2, r.width) + 'px';
                box.style.height = Math.max(2, r.height) + 'px';
                const tag = el.tagName ? el.tagName.toLowerCase() : 'node';
                const id = el.id ? '#' + el.id : '';
                const cls = typeof el.className === 'string' && el.className.trim()
                    ? '.' + el.className.trim().split(/\s+/).slice(0, 2).join('.')
                    : '';
                tip.textContent = tag + id + cls + '  ' + Math.round(r.width) + '×' + Math.round(r.height);
                tip.style.top = r.top < 26 ? (r.height + 4) + 'px' : '-22px';
            };
            window.addEventListener('mousemove', onMove, true);
            window.__yiDesignModeCleanup = () => {
                window.removeEventListener('mousemove', onMove, true);
                box.remove();
            };
            return true;
        })()"#;
        let _ = self.cdp().call(Some(&tab.session), "Runtime.evaluate", json!({
            "expression": setup,
            "returnByValue": true
        })).await?;
        Ok(json!({ "enabled": true }))
    }

    /// Inspect the DOM element at viewport coordinates `(x, y)` (CSS pixels), returning selector,
    /// component / source location hints (React Fiber / Vue / Vite), computed layout styles, outerHTML,
    /// bounding box, and a clipped PNG screenshot (base64 data URL).
    pub async fn inspect_pick(&self, x: f64, y: f64) -> Result<Value> {
        let tab = self.current_raw()?;
        let probe = format!(
            r#"(function(px, py) {{
                const ov = document.getElementById('__yi_design_overlay');
                if (ov) ov.style.display = 'none';
                const el = document.elementFromPoint(px, py);
                if (!el) return null;
                const r = el.getBoundingClientRect();
                const cs = window.getComputedStyle(el);
                function cssSelector(node) {{
                    if (node.id && /^[A-Za-z_][\w-]*$/.test(node.id)) return '#' + node.id;
                    const parts = [];
                    let cur = node;
                    while (cur && cur.nodeType === 1 && parts.length < 5) {{
                        let seg = cur.tagName.toLowerCase();
                        if (cur.id && /^[A-Za-z_][\w-]*$/.test(cur.id)) {{
                            parts.unshift('#' + cur.id);
                            break;
                        }}
                        const cls = typeof cur.className === 'string'
                            ? cur.className.trim().split(/\s+/).filter(Boolean).slice(0, 2)
                            : [];
                        if (cls.length) seg += '.' + cls.join('.');
                        if (cur.parentElement) {{
                            const sibs = Array.from(cur.parentElement.children).filter(c => c.tagName === cur.tagName);
                            if (sibs.length > 1) seg += ':nth-of-type(' + (sibs.indexOf(cur) + 1) + ')';
                        }}
                        parts.unshift(seg);
                        cur = cur.parentElement;
                    }}
                    return parts.join(' > ');
                }}
                let component = null;
                let sourceFile = null;
                let sourceLine = null;
                let sourceColumn = null;
                // React Fiber inspection
                try {{
                    const fk = Object.keys(el).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
                    if (fk) {{
                        let f = el[fk];
                        let hops = 0;
                        while (f && hops < 24) {{
                            hops++;
                            if (!sourceFile && f._debugSource && f._debugSource.fileName) {{
                                sourceFile = String(f._debugSource.fileName);
                                sourceLine = Number(f._debugSource.lineNumber) || null;
                                sourceColumn = Number(f._debugSource.columnNumber) || null;
                            }}
                            const t = f.type;
                            if (!component && t && (typeof t === 'function' || typeof t === 'object')) {{
                                const nm = t.displayName || t.name || (t.render && (t.render.displayName || t.render.name));
                                if (nm && /^[A-Z]/.test(nm)) component = String(nm);
                            }}
                            if (component && sourceFile) break;
                            f = f.return || f._debugOwner;
                        }}
                    }}
                }} catch(_) {{}}
                // Vue 3 inspection
                try {{
                    if (!component && el.__vueParentComponent) {{
                        const v = el.__vueParentComponent;
                        const t = v.type || {{}};
                        component = t.name || t.__name || null;
                        if (!sourceFile && t.__file) sourceFile = String(t.__file);
                    }}
                }} catch(_) {{}}
                // Vite / Inspector attributes
                try {{
                    let cur = el;
                    let depth = 0;
                    while (cur && depth < 6 && !sourceFile) {{
                        depth++;
                        const attr = cur.getAttribute && (cur.getAttribute('data-v-inspector') || cur.getAttribute('data-source-loc') || cur.getAttribute('data-inspector-line'));
                        if (attr) {{
                            const m = attr.match(/^(.+?):(\d+)(?::(\d+))?$/);
                            if (m) {{
                                sourceFile = m[1];
                                sourceLine = Number(m[2]) || null;
                                sourceColumn = m[3] ? Number(m[3]) : null;
                            }} else {{
                                sourceFile = attr;
                            }}
                            break;
                        }}
                        cur = cur.parentElement;
                    }}
                }} catch(_) {{}}
                const styleKeys = ['display','position','width','height','margin','padding','fontSize','fontWeight','lineHeight','color','backgroundColor','border','borderRadius','gap','flexDirection','alignItems','justifyContent','zIndex'];
                const computedStyles = {{}};
                for (const k of styleKeys) {{
                    const v = cs[k];
                    if (v && v !== 'none' && v !== 'normal' && v !== '0px' && v !== 'auto' && v !== 'rgba(0, 0, 0, 0)') {{
                        computedStyles[k] = v;
                    }}
                }}
                let html = '';
                try {{ html = String(el.outerHTML || ''); }} catch(_) {{}}
                if (html.length > 2048) html = html.slice(0, 2048) + '...';
                let text = '';
                try {{ text = String(el.innerText || el.textContent || '').trim().slice(0, 300); }} catch(_) {{}}
                return {{
                    tag: el.tagName ? el.tagName.toLowerCase() : '',
                    id: el.id || null,
                    classes: typeof el.className === 'string' ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 12) : [],
                    selector: cssSelector(el),
                    component,
                    sourceFile,
                    sourceLine,
                    sourceColumn,
                    outerHtml: html,
                    text,
                    url: location.href,
                    computedStyles,
                    rect: {{
                        x: Math.round(r.left * 100) / 100,
                        y: Math.round(r.top * 100) / 100,
                        width: Math.round(r.width * 100) / 100,
                        height: Math.round(r.height * 100) / 100,
                        pageX: Math.round((r.left + window.scrollX) * 100) / 100,
                        pageY: Math.round((r.top + window.scrollY) * 100) / 100,
                        viewportWidth: window.innerWidth,
                        viewportHeight: window.innerHeight
                    }}
                }};
            }})({x}, {y})"#
        );
        let res = self.cdp().call(Some(&tab.session), "Runtime.evaluate", json!({
            "expression": probe,
            "returnByValue": true
        })).await?;
        let mut val = res["result"]["value"].clone();
        if val.is_null() {
            bail!("No element found at ({x}, {y})");
        }
        // Capture a clipped screenshot around the picked element with 12px padding.
        if let Some(rect) = val.get("rect") {
            let rx = rect["pageX"].as_f64().unwrap_or(0.0);
            let ry = rect["pageY"].as_f64().unwrap_or(0.0);
            let rw = rect["width"].as_f64().unwrap_or(0.0);
            let rh = rect["height"].as_f64().unwrap_or(0.0);
            if rw >= 1.0 && rh >= 1.0 {
                let pad = 12.0;
                let clip_x = (rx - pad).max(0.0);
                let clip_y = (ry - pad).max(0.0);
                let clip_w = (rw + pad * 2.0).clamp(16.0, 1280.0);
                let clip_h = (rh + pad * 2.0).clamp(16.0, 960.0);
                if let Ok(shot) = self.cdp().call(Some(&tab.session), "Page.captureScreenshot", json!({
                    "format": "png",
                    "clip": {
                        "x": clip_x,
                        "y": clip_y,
                        "width": clip_w,
                        "height": clip_h,
                        "scale": 1.0
                    }
                })).await {
                    if let Some(b64) = shot["data"].as_str().filter(|s| !s.is_empty()) {
                        val["screenshot"] = json!(format!("data:image/png;base64,{b64}"));
                    }
                }
            }
        }
        Ok(val)
    }
}

/// Line diff of two snapshots: `+` added, `-` removed, unchanged lines left out. LCS on lines; very large pairs
/// fall back to set difference
pub fn diff_lines(old: &str, new: &str) -> (String, usize, usize) {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let mut out = vec![];
    let (mut add, mut del) = (0, 0);
    if a.len().saturating_mul(b.len()) > 4_000_000 {
        let sa: std::collections::HashSet<&str> = a.iter().copied().collect();
        let sb: std::collections::HashSet<&str> = b.iter().copied().collect();
        for l in &a {
            if !sb.contains(l) {
                out.push(format!("- {l}"));
                del += 1;
            }
        }
        for l in &b {
            if !sa.contains(l) {
                out.push(format!("+ {l}"));
                add += 1;
            }
        }
        return (out.join("\n"), add, del);
    }
    let (n, m) = (a.len(), b.len());
    let mut t = vec![0u32; (n + 1) * (m + 1)];
    let at = |i: usize, j: usize| i * (m + 1) + j;
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            t[at(i, j)] = if a[i] == b[j] { t[at(i + 1, j + 1)] + 1 } else { t[at(i + 1, j)].max(t[at(i, j + 1)]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if j < m && (i == n || t[at(i, j + 1)] >= t[at(i + 1, j)]) {
            out.push(format!("+ {}", b[j]));
            add += 1;
            j += 1;
        } else {
            out.push(format!("- {}", a[i]));
            del += 1;
            i += 1;
        }
    }
    (out.join("\n"), add, del)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices() {
        assert_eq!(device("iphone-15").map(|d| (d.0, d.1)), Some((393, 852)));
        assert_eq!(device("Desktop").map(|d| d.3), Some(""));
        assert!(device("nokia").is_none());
    }

    #[test]
    fn snapshot_diff() {
        let (d, add, del) = diff_lines("- a\n- b\n- c", "- a\n- c\n- d");
        assert_eq!(d, "- - b\n+ - d");
        assert_eq!((add, del), (1, 1));
        assert_eq!(diff_lines("x", "x"), (String::new(), 0, 0));
    }

    #[test]
    fn raw_cookie_mapping_and_samesite_guard() {
        let pk_obj = json!({ "topLevelSite": "https://parent.example", "hasCrossSiteAncestor": true });
        let parsed = raw_cookie_from_cdp(&json!({
            "name": "sid",
            "value": "abc",
            "domain": ".example.com",
            "path": "/app",
            "expires": -1,
            "httpOnly": true,
            "secure": false,
            "sameSite": "None",
            "partitionKey": pk_obj
        }))
        .unwrap();
        assert_eq!(parsed.expires, None);
        assert!(parsed.http_only);
        assert_eq!(parsed.same_site.as_deref(), Some("None"));
        assert_eq!(parsed.partition_key.as_ref(), Some(&pk_obj));

        let param = cdp_cookie_param(&parsed, None).unwrap();
        assert_eq!(param["secure"], json!(true));
        assert_eq!(param["sameSite"], json!("None"));
        assert_eq!(param["domain"], json!(".example.com"));
        assert_eq!(param["partitionKey"], pk_obj);
        assert!(param.get("expires").is_none());

        let str_pk = raw_cookie_from_cdp(&json!({
            "name": "chips",
            "value": "1",
            "domain": "a.test",
            "partitionKey": "https://top.test"
        }))
        .unwrap();
        let pk_param = cdp_cookie_param(&str_pk, None).unwrap();
        assert_eq!(pk_param["partitionKey"], json!("https://top.test"));
        assert_eq!(pk_param["secure"], json!(true));
        assert_eq!(pk_param["url"], json!("https://a.test/"));
        assert!(pk_param.get("domain").is_none());

        // __Host- prefixed cookies must omit `domain`, enforce `secure=true` + `path=/`, and supply an https `url`
        let host_prefixed = RawCookie {
            name: "__Host-user_session_same_site".into(),
            value: "tok".into(),
            domain: "github.com".into(),
            path: "/custom".into(),
            expires: None,
            http_only: true,
            secure: false,
            same_site: Some("Strict".into()),
            partition_key: None,
        };
        let hp_param = cdp_cookie_param(&host_prefixed, None).unwrap();
        assert!(hp_param.get("domain").is_none());
        assert_eq!(hp_param["url"], json!("https://github.com/"));
        assert_eq!(hp_param["path"], json!("/"));
        assert_eq!(hp_param["secure"], json!(true));
        assert_eq!(hp_param["httpOnly"], json!(true));

        // Even if a __Host- cookie carries a leading dot from a bad import, sanitize it to host-only `url`
        let host_dotted = RawCookie { domain: ".github.com".into(), ..host_prefixed.clone() };
        let hd_param = cdp_cookie_param(&host_dotted, None).unwrap();
        assert!(hd_param.get("domain").is_none());
        assert_eq!(hd_param["url"], json!("https://github.com/"));

        // __Secure- domain cookie preserves `.domain` and forces `secure=true`
        let secure_domain = RawCookie {
            name: "__Secure-1PSID".into(),
            value: "abc".into(),
            domain: ".google.com".into(),
            path: "/".into(),
            expires: Some(1900000000.0),
            http_only: true,
            secure: false,
            same_site: Some("Lax".into()),
            partition_key: None,
        };
        let sd_param = cdp_cookie_param(&secure_domain, None).unwrap();
        assert_eq!(sd_param["domain"], json!(".google.com"));
        assert!(sd_param.get("url").is_none());
        assert_eq!(sd_param["secure"], json!(true));

        // Host-only cookie (no leading dot) omits `domain` and preserves its explicit `path`
        let host_only = RawCookie {
            name: "sid".into(),
            value: "123".into(),
            domain: "app.example.com".into(),
            path: "/admin".into(),
            expires: None,
            http_only: true,
            secure: false,
            same_site: Some("Lax".into()),
            partition_key: None,
        };
        let ho_param = cdp_cookie_param(&host_only, None).unwrap();
        assert!(ho_param.get("domain").is_none());
        assert_eq!(ho_param["url"], json!("http://app.example.com/"));
        assert_eq!(ho_param["path"], json!("/admin"));

        // IPv6 host-only cookie wraps bare literal in brackets, while host:port is left intact
        let ipv6_cookie = RawCookie { domain: "::1".into(), ..host_only.clone() };
        let ipv6_param = cdp_cookie_param(&ipv6_cookie, None).unwrap();
        assert!(ipv6_param.get("domain").is_none());
        assert_eq!(ipv6_param["url"], json!("http://[::1]/"));

        let host_port_cookie = RawCookie { domain: "localhost:3000".into(), ..host_only };
        let hp_url_param = cdp_cookie_param(&host_port_cookie, None).unwrap();
        assert!(hp_url_param.get("domain").is_none());
        assert_eq!(hp_url_param["url"], json!("http://localhost:3000/"));
    }

    #[test]
    fn zoom_metrics_calculation() {
        assert_eq!(effective_zoom_metrics(None, None, None), None);
        assert_eq!(effective_zoom_metrics(None, None, Some(1.0)), None);
        assert_eq!(effective_zoom_metrics(None, None, Some(0.25)), Some((5120, 2880, 0.25)));
        assert_eq!(effective_zoom_metrics(None, None, Some(0.33)), Some((3879, 2182, 0.33)));
        assert_eq!(effective_zoom_metrics(None, None, Some(0.5)), Some((2560, 1440, 0.5)));
        assert_eq!(effective_zoom_metrics(None, None, Some(3.0)), Some((427, 240, 3.0)));
        assert_eq!(effective_zoom_metrics(None, None, Some(1.25)), Some((1024, 576, 1.25)));
        assert_eq!(effective_zoom_metrics(None, None, Some(0.8)), Some((1600, 900, 0.8)));
        assert_eq!(effective_zoom_metrics(Some((900, 1000)), Some(2.0), Some(1.25)), Some((720, 800, 2.5)));
        assert_eq!(effective_zoom_metrics(Some((900, 1000)), None, Some(1.0)), Some((900, 1000, 0.0)));

        let levels = [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
        for (vp, sc) in [((1280, 720), 1.0), ((1920, 1080), 1.0), ((200, 200), 2.0)] {
            for pair in levels.windows(2) {
                let a = effective_zoom_metrics(Some(vp), Some(sc), Some(pair[0])).unwrap();
                let b = effective_zoom_metrics(Some(vp), Some(sc), Some(pair[1])).unwrap();
                assert_ne!(a, b, "zoom metrics must differ for {} vs {} at {:?}x{}", pair[0], pair[1], vp, sc);
            }
        }
        assert_eq!(effective_zoom_metrics(Some((200, 200)), Some(2.0), Some(2.0)), Some((100, 100, 4.0)));
        assert_eq!(effective_zoom_metrics(Some((200, 200)), Some(2.0), Some(2.5)), Some((80, 80, 4.0)));
        assert_eq!(effective_zoom_metrics(Some((200, 200)), Some(2.0), Some(3.0)), Some((67, 67, 4.0)));

        // Largest legal viewport (3840x2160) clamps below-47% zooms instead of reporting no-op 25%/33% labels
        assert_eq!(effective_zoom_bounds(None), (0.25, 3.0));
        assert_eq!(effective_zoom_bounds(Some((1920, 1080))), (0.25, 3.0));
        assert_eq!(effective_zoom_bounds(Some((3840, 2160))), (0.47, 3.0));
        assert_eq!(effective_zoom_for_viewport(Some((3840, 2160)), Some(0.25)), 0.47);
        assert_eq!(effective_zoom_for_viewport(Some((3840, 2160)), Some(0.33)), 0.47);
        assert_eq!(effective_zoom_metrics(Some((3840, 2160)), Some(1.0), Some(0.25)), Some((8170, 4596, 0.47)));
    }
}
