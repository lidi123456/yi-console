//! Browser sessions, browser profiles, bookmarks, AI browser use, and Computer Use leases.

use super::*;

impl Hub {
    /// One-shot startup migration retiring the legacy single global `browser/profiles/persistent` folder into a named
    /// `browser_profiles` container (marked `is_default` when `settings.browser.persistent_profile` was enabled).
    pub fn migrate_legacy_persistent_profile(&self) {
        const META_KEY: &str = "browser.migrated_persistent_profile_v1";
        if self.store.meta_get(META_KEY).ok().flatten().as_deref() == Some("1") {
            return;
        }
        let was_enabled = self.settings.read().unwrap().browser.persistent_profile;
        let candidate_id = format!("bp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let migrated_disk = crate::browser::migrate_legacy_persistent_dir(&candidate_id).unwrap_or(false);
        if migrated_disk || was_enabled {
            let has_default = self.store.default_browser_profile().ok().flatten().is_some();
            if migrated_disk {
                let now = now_ms();
                let prof = BrowserProfile {
                    id: candidate_id,
                    name: "Saved Logins".to_string(),
                    color: "blue".to_string(),
                    is_default: was_enabled && !has_default,
                    created_at: now,
                    updated_at: now,
                };
                let _ = self.store.save_browser_profile(&prof);
            } else if was_enabled && !has_default {
                if let Ok(mut existing) = self.store.list_browser_profiles() {
                    if let Some(first) = existing.first_mut() {
                        first.is_default = true;
                        let _ = self.store.save_browser_profile(first);
                    }
                }
            }
            if was_enabled {
                let _guard = self.settings_write.lock().unwrap();
                let mut next = self.settings.read().unwrap().clone();
                if next.browser.persistent_profile {
                    next.browser.persistent_profile = false;
                    let _ = crate::settings::save(&next);
                    *self.settings.write().unwrap() = next;
                }
            }
        }
        let _ = self.store.meta_set(META_KEY, "1");
    }

    pub(crate) fn set_session_browser_profile(&self, sid: &str, profile_id: Option<String>) {
        if let Ok(rt) = self.get(sid) {
            self.persist_info_best_effort(&rt, |info| {
                if info.browser_profile_id == profile_id {
                    return false;
                }
                info.browser_profile_id = profile_id.clone();
                true
            });
        }
    }

    pub(super) fn resolve_ai_browser_profile(&self, requested: Option<&str>) -> Result<Option<BrowserProfile>> {
        match requested.map(str::trim) {
            Some(raw) if matches!(raw.to_ascii_lowercase().as_str(), "ephemeral" | "sandbox" | "temp" | "temporary" | "none") => {
                Ok(None)
            }
            Some(pid) if !pid.is_empty() => {
                if !crate::browser::is_safe_profile_id(pid) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.invalidProfileId",
                        "Invalid container ID",
                    )
                    .into());
                }
                let prof = self.store.get_browser_profile(pid)?.ok_or_else(|| {
                    AppError::coded(
                        error_codes::NOT_FOUND,
                        "browser.profileNotFound",
                        format!("Browser container not found: {pid}"),
                    )
                    .param("id", pid)
                })?;
                Ok(Some(prof))
            }
            _ => self.store.default_browser_profile(),
        }
    }

    /// Kill, delete, /clear and mode switches end computer use and the AI browser
    pub(super) fn revoke_desktop(&self, sid: &str) {
        let _ = self.desktop.change(sid, "stop");
        self.desktop.cancel_pending_confirms(self, sid);
        let _ = self.browsers.change(sid, "stop");
        if let Ok(rt) = self.get(sid) {
            self.persist_info_best_effort(&rt, |info| {
                if !info.computer_use && !info.browser_use && info.browser_profile_id.is_none() {
                    return false;
                }
                info.computer_use = false;
                info.browser_use = false;
                info.browser_profile_id = None;
                true
            });
        }
    }

    fn revoke_browser(&self, sid: &str) {
        let _ = self.browsers.change(sid, "stop");
        if let Ok(rt) = self.get(sid) {
            self.persist_info_best_effort(&rt, |info| {
                if !info.browser_use && info.browser_profile_id.is_none() {
                    return false;
                }
                info.browser_use = false;
                info.browser_profile_id = None;
                true
            });
        }
    }

    /// `browserUse.status`
    pub fn browser_status(&self, sid: Option<&str>) -> Value {
        let mut st = self.browsers.status(sid, &self.settings.read().unwrap());
        if let Some(pid) = st["profileId"].as_str().map(str::to_string) {
            if let Ok(Some(prof)) = self.store.get_browser_profile(&pid) {
                st["profileName"] = json!(prof.name);
                st["profileColor"] = json!(prof.color);
            }
        }
        if let Ok(Some(def)) = self.store.default_browser_profile() {
            st["defaultProfileId"] = json!(def.id);
            st["defaultProfileName"] = json!(def.name);
            st["defaultProfileColor"] = json!(def.color);
        }
        st
    }

    /// `session.browserUse`: enable / stop / pause / resume / setProfile. For AI sessions this toggles `yi_browser`; for
    /// `ToolKind::Browser` sessions and File Panel CDP views (`fpweb-...`) it controls the persistent container Chrome directly.
    pub async fn browser_use(self: &Arc<Self>, sid: &str, action: &str, p: &Value) -> Result<Value> {
        let settings = self.settings.read().unwrap().clone();
        if crate::browser::is_panel_view_id(sid) {
            if matches!(action, "stop" | "disable") {
                self.browsers.close_container_slot(sid).await;
                return Ok(self.browser_status(Some(sid)));
            }
            if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !crate::browser::is_safe_profile_id(pid) {
                    return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
                }
                if self.store.get_browser_profile(pid)?.is_none() {
                    return Err(AppError::coded(
                        error_codes::NOT_FOUND,
                        "browser.profileNotFound",
                        format!("Browser container not found: {pid}"),
                    )
                    .param("id", pid)
                    .into());
                }
                self.browsers.configure_panel_view(sid, pid, &settings)?;
            }
            match action {
                "start" => self.browsers.start(sid, &settings).await?,
                "size" => self.browsers.view_size(sid, p, &settings).await?,
                "zoom" => self.browsers.view_zoom(sid, p["zoom"].as_f64().unwrap_or(1.0), &settings).await?,
                "open" | "back" | "forward" | "reload" | "tab" | "new" | "close" | "select" | "syncTabs" => {
                    self.browsers.navigate(sid, action, p, &settings).await?;
                }
                "headed" | "headless" => self.browsers.restart(sid, action == "headless", &settings).await?,
                _ => {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.unknownCommand",
                        "Unknown browser control command",
                    )
                    .into());
                }
            }
            return Ok(self.browser_status(Some(sid)));
        }

        let rt = self.get(sid)?;
        let info = rt.info.lock().unwrap().clone();
        let is_browser_session = info.tool == ToolKind::Browser;
        if !is_browser_session && (info.mode != SessionMode::Structured || !self.session_supports_mcp(&info)) {
            return Err(AppError::unsupported("browser.chatModeOnly", "AI Browser is only supported in AI chat mode").into());
        }
        if is_browser_session {
            let meta = info
                .browser
                .as_ref()
                .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
            if meta.engine != BrowserEngine::Cdp && !matches!(action, "stop" | "disable") {
                return Err(AppError::unsupported(
                    "browser.requiresCdpMode",
                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                )
                .into());
            }
            if matches!(action, "start" | "size" | "zoom" | "open" | "back" | "forward" | "reload" | "tab" | "new" | "close" | "select" | "headed" | "headless") {
                self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
            }
        }
        match action {
            // The person's own use of the live view: no timeline entry
            "start" => {
                self.browsers.start(sid, &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "size" => {
                self.browsers.view_size(sid, p, &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "zoom" => {
                self.browsers.view_zoom(sid, p["zoom"].as_f64().unwrap_or(1.0), &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "open" | "back" | "forward" | "reload" | "tab" | "new" | "close" | "select" | "syncTabs" => {
                self.browsers.navigate(sid, action, p, &settings).await?;
                return Ok(self.browser_status(Some(sid)));
            }
            "headed" | "headless" => {
                self.browsers.restart(sid, action == "headless", &settings).await?;
                if !is_browser_session {
                    self.desktop_event(sid, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: action.into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
                }
                return Ok(self.browser_status(Some(sid)));
            }
            _ => {}
        }
        if is_browser_session {
            match action {
                "stop" | "disable" => self.browsers.close_container_slot(sid).await,
                "pause" | "resume" => self.browsers.change(sid, action)?,
                _ => {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.unknownCommand",
                        "Unknown browser control command",
                    )
                    .into());
                }
            }
            return Ok(self.browser_status(Some(sid)));
        }
        if action == "setProfile" {
            let target_prof = self.resolve_ai_browser_profile(p["profileId"].as_str())?;
            if self.browsers.enabled(sid) {
                self.browsers
                    .switch_profile(
                        sid,
                        target_prof.as_ref().map(|x| x.id.as_str()),
                        target_prof.as_ref().map(|x| x.name.as_str()),
                        &settings,
                    )
                    .await?;
                self.persist_info(&rt, |info| {
                    info.browser_use = true;
                    info.browser_profile_id = target_prof.as_ref().map(|x| x.id.clone());
                    true
                })?;
                if let Some(url) = p["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    self.browsers.navigate(sid, "open", &json!({ "url": url }), &settings).await?;
                }
                return Ok(self.browser_status(Some(sid)));
            }
            // Fall through to enable when not yet enabled
        }
        if action == "enable" || action == "setProfile" {
            let hub_bg = self.clone();
            let rt_bg = rt.clone();
            let sid_bg = sid.to_string();
            let profile_id = p["profileId"].as_str().map(str::to_string);
            let settings_bg = settings.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let _delivery = rt_bg.delivery_lock.lock().unwrap();
                if let Some(err) = rt_bg.busy_transition_error() {
                    return Err(err.into());
                }
                let live_busy = {
                    let i = rt_bg.info.lock().unwrap();
                    matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                        || (i.status == SessionStatus::Starting
                            && i.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                };
                if live_busy {
                    return Err(AppError::busy("browser.stopReplyFirst", "Stop the current reply before enabling AI Browser").into());
                }
                let target_prof = hub_bg.resolve_ai_browser_profile(profile_id.as_deref())?;
                hub_bg.browsers.configure_with_profile(
                    &sid_bg,
                    target_prof.as_ref().map(|x| x.id.as_str()),
                    &settings_bg,
                )?;
                let active_pid = target_prof.map(|x| x.id);
                hub_bg.persist_info(&rt_bg, |info| {
                    info.browser_use = hub_bg.browsers.enabled(&sid_bg);
                    info.browser_profile_id = if info.browser_use { active_pid.clone() } else { None };
                    true
                })?;
                if let Err(error) = hub_bg.relaunch(&rt_bg) {
                    hub_bg.revoke_browser(&sid_bg);
                    return Err(error);
                }
                Ok(())
            })
            .await??;
            if let Some(url) = p["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                self.browsers.navigate(sid, "open", &json!({ "url": url }), &settings).await?;
            }
            self.desktop_event(sid, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: "enable".into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
            return Ok(self.browser_status(Some(sid)));
        }
        self.browsers.change(sid, action)?;
        let still_enabled = self.browsers.enabled(sid);
        let active_pid = if still_enabled { self.browsers.session_profile_id(sid) } else { None };
        self.persist_info(&rt, |info| {
            info.browser_use = still_enabled;
            info.browser_profile_id = active_pid.clone();
            true
        })?;
        self.desktop_event(sid, EventBody::BrowserUse { action_id: uuid::Uuid::new_v4().to_string(), tool: action.into(), status: "control".into(), message: String::new(), duration_ms: 0, url: String::new(), images: vec![] });
        Ok(self.browser_status(Some(sid)))
    }

    pub fn desktop_event(&self, sid: &str, event: EventBody) { self.emit(sid, 0, event); }

    pub async fn computer_use(self: &Arc<Self>, sid: &str, action: &str) -> Result<Value> {
        let rt = self.get(sid)?;
        let info = rt.info.lock().unwrap().clone();
        if info.mode != SessionMode::Structured || !self.session_supports_mcp(&info) {
            return Err(AppError::unsupported("computerUse.chatModeOnly", "Computer Use is only supported in AI chat mode").into());
        }
        if action == "capture" {
            self.desktop.capture(self, sid).await?;
            return Ok(self.desktop.status(Some(sid)));
        }
        // macOS: open the System Settings pane of one grant ("settings:accessibility" / "settings:screenRecording")
        if let Some(kind) = action.strip_prefix("settings:") {
            self.desktop.open_settings(kind)?;
            return Ok(self.desktop.status_checked(Some(sid)).await);
        }
        if action == "enable" {
            let hub_bg = self.clone();
            let rt_bg = rt.clone();
            let sid_bg = sid.to_string();
            let relaunch_err = tokio::task::spawn_blocking(move || -> Result<Option<anyhow::Error>> {
                let _delivery = rt_bg.delivery_lock.lock().unwrap();
                if let Some(err) = rt_bg.busy_transition_error() {
                    return Err(err.into());
                }
                let live_busy = {
                    let i = rt_bg.info.lock().unwrap();
                    matches!(i.status, SessionStatus::Running | SessionStatus::WaitingPermission)
                        || (i.status == SessionStatus::Starting
                            && i.turn.as_ref().is_some_and(|t| t.ended_at.is_none()))
                };
                if live_busy {
                    return Err(AppError::busy("computerUse.stopReplyFirst", "Stop the current reply before enabling Computer Use").into());
                }
                // Scope covers the whole desktop so the model picks windows itself
                hub_bg.desktop.configure(&sid_bg)?;
                hub_bg.persist_info(&rt_bg, |info| {
                    info.computer_use = hub_bg.desktop.status(Some(&sid_bg))["enabled"] == true;
                    true
                })?;
                // Attach the new MCP entry while continuing the same CLI session.
                match hub_bg.relaunch(&rt_bg) {
                    Ok(()) => Ok(None),
                    Err(error) => {
                        hub_bg.revoke_desktop(&sid_bg);
                        Ok(Some(error))
                    }
                }
            })
            .await??;
            if let Some(error) = relaunch_err {
                self.desktop.close_if_idle().await;
                return Err(error);
            }
            // Pre-warm the native desktop driver & window list cache only after relaunch succeeds
            // so a failed enable never leaves an orphan driver process behind.
            let warm_hub = self.clone();
            tokio::spawn(async move {
                warm_hub.desktop.warmup().await;
            });
        } else {
            self.desktop.change(sid, action)?;
            if matches!(action, "disable" | "stop" | "pause") {
                self.desktop.cancel_pending_confirms(self, sid);
            }
            self.desktop.close_if_idle().await;
            self.persist_info(&rt, |info| {
                info.computer_use = self.desktop.status(Some(sid))["enabled"] == true;
                true
            })?;
        }
        // Turning off does not interrupt the reply (the user stops it if they want); the revoked ticket refuses further desktop calls.
        self.desktop_event(sid, EventBody::ComputerUse { action_id: uuid::Uuid::new_v4().to_string(), tool: action.into(), status: "control".into(), message: String::new(), duration_ms: 0, images: vec![] });
        Ok(self.desktop.status_checked(Some(sid)).await)
    }

    pub(super) fn is_browser_copilot(&self, info: &SessionInfo) -> bool {
        if !info.side_chat || info.mode != SessionMode::Structured || !self.session_supports_mcp(info) {
            return false;
        }
        let Some(pid) = info.parent_id.as_deref() else {
            return false;
        };
        self.info(pid)
            .ok()
            .is_some_and(|p| p.tool == ToolKind::Browser && p.browser.as_ref().is_some_and(|b| b.engine == BrowserEngine::Cdp))
    }

    pub(super) fn ensure_copilot_browser(&self, info: &SessionInfo) -> bool {
        if !info.side_chat || info.mode != SessionMode::Structured || !self.session_supports_mcp(info) {
            return false;
        }
        let Some(pid) = info.parent_id.as_deref() else {
            return false;
        };
        let Ok(parent) = self.info(pid) else {
            return false;
        };
        if parent.tool != ToolKind::Browser {
            return false;
        }
        let Some(meta) = parent.browser.as_ref().filter(|b| b.engine == BrowserEngine::Cdp) else {
            return false;
        };
        let settings = self.settings.read().unwrap().clone();
        let ok = self.browsers.configure_container(&parent.id, &meta.profile_id, &settings).is_ok()
            && self.browsers.configure_shared(&info.id, &parent.id, &settings).is_ok();
        if ok {
            let target_pid = Some(meta.profile_id.clone());
            if let Ok(crt) = self.get(&info.id) {
                self.persist_info_best_effort(&crt, |ci| {
                    if ci.browser_use && ci.browser_profile_id == target_pid {
                        return false;
                    }
                    ci.browser_use = true;
                    ci.browser_profile_id = target_pid.clone();
                    true
                });
            }
        }
        ok
    }

    /// Collect session IDs of all live `ToolKind::Browser` parent sessions so shared Ask AI Copilot
    /// `side_chat` children are not double-counted or treated as independent profile consumers.
    fn live_browser_session_ids(&self, rts: &[Arc<SessionRt>]) -> HashSet<String> {
        let mut ids = HashSet::new();
        for rt in rts {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = rt.info.lock().unwrap();
            if i.tool == ToolKind::Browser || i.browser.is_some() {
                ids.insert(i.id.clone());
            }
        }
        ids
    }

    /// Whether any session (Browser session or AI session via `browser_profile_id`) or active browser grant
    /// (such as a File Panel `fpweb-*` CDP tab) other than `excluding_sid` (and its child sessions) references `profile_id`.
    pub fn is_profile_referenced_excluding(&self, profile_id: &str, excluding_sid: Option<&str>) -> bool {
        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let browser_parents = self.live_browser_session_ids(&rts);
        for other in rts {
            if other.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = other.info.lock().unwrap();
            if excluding_sid.is_some_and(|ex| i.id == ex || i.parent_id.as_deref() == Some(ex)) {
                continue;
            }
            if i.side_chat && i.parent_id.as_ref().is_some_and(|p| browser_parents.contains(p)) {
                continue;
            }
            if i.browser.as_ref().is_some_and(|b| b.profile_id == profile_id)
                || i.browser_profile_id.as_deref() == Some(profile_id)
            {
                return true;
            }
        }
        self.browsers.has_grants_for_profile_excluding(profile_id, excluding_sid)
    }

    /// Async pre-delete cleanup for `SESSION_DELETE`: closes the session's browser scope and, when deleting an
    /// unreferenced container (`delete_profile || !meta.persist`), shuts down its `ProfileHost` Chrome before disk removal.
    pub async fn prepare_session_delete(&self, sid: &str, delete_profile: bool) {
        let browser_meta = self
            .get(sid)
            .ok()
            .and_then(|rt| rt.info.lock().unwrap().browser.clone());
        if let Some(meta) = browser_meta {
            self.browsers.close_container_slot(sid).await;
            if (delete_profile || !meta.persist)
                && !self.is_profile_referenced_excluding(&meta.profile_id, Some(sid))
            {
                self.browsers.close_profile_slots(&meta.profile_id).await;
            }
        }
    }

    fn count_profile_consumers(&self) -> HashMap<String, u32> {
        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let browser_parents = self.live_browser_session_ids(&rts);
        let mut counts: HashMap<String, u32> = HashMap::new();
        let mut counted_sids: HashSet<String> = HashSet::new();
        for rt in rts {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = rt.info.lock().unwrap();
            if let Some(b) = &i.browser {
                *counts.entry(b.profile_id.clone()).or_default() += 1;
                counted_sids.insert(i.id.clone());
            } else if i.side_chat && i.parent_id.as_ref().is_some_and(|p| browser_parents.contains(p)) {
                // Shared Ask AI Copilot side chat follows its parent Browser session (matches `active_profile_counts` skipping `g.shared`).
                counted_sids.insert(i.id.clone());
            } else if let Some(pid) = &i.browser_profile_id {
                *counts.entry(pid.clone()).or_default() += 1;
                counted_sids.insert(i.id.clone());
            }
        }
        for (pid, n) in self.browsers.active_profile_counts(&counted_sids) {
            *counts.entry(pid).or_default() += n;
        }
        counts
    }

    pub fn list_browser_profiles(&self) -> Result<Vec<BrowserProfileView>> {
        let profiles = self.store.list_browser_profiles()?;
        let counts = self.count_profile_consumers();
        Ok(profiles
            .into_iter()
            .map(|profile| {
                let session_count = counts.get(&profile.id).copied().unwrap_or(0);
                let cdp_size_bytes = crate::browser::dir_size_bytes(&crate::browser::container_dir(&profile.id));
                BrowserProfileView {
                    profile,
                    session_count,
                    cdp_size_bytes,
                }
            })
            .collect())
    }

    pub fn create_browser_profile(&self, p: &Value) -> Result<BrowserProfileView> {
        let now = now_ms();
        let id = format!("bp-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let name = p["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let count = self.store.list_browser_profiles().map(|v| v.len() + 1).unwrap_or(1);
                format!("Container {count}")
            });
        let color = normalize_browser_color(p["color"].as_str());
        let is_default = p["isDefault"].as_bool().unwrap_or(false);
        if let Some(src) = p["cloneFrom"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if !crate::browser::is_safe_profile_id(src) || self.store.get_browser_profile(src)?.is_none() {
                return Err(AppError::coded(
                    error_codes::NOT_FOUND,
                    "browser.cloneSourceNotFound",
                    format!("Source container to clone not found: {src}"),
                )
                .param("id", src)
                .into());
            }
            crate::browser::clone_container_dir(src, &id)?;
        }
        let profile = BrowserProfile { id: id.clone(), name, color, is_default, created_at: now, updated_at: now };
        self.store.save_browser_profile(&profile)?;
        let cdp_size_bytes = crate::browser::dir_size_bytes(&crate::browser::container_dir(&id));
        Ok(BrowserProfileView { profile, session_count: 0, cdp_size_bytes })
    }

    pub fn update_browser_profile(&self, id: &str, p: &Value) -> Result<BrowserProfileView> {
        if !crate::browser::is_safe_profile_id(id) {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
        }
        let mut profile = self
            .store
            .get_browser_profile(id)?
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "browser.profileNotFound",
                    format!("Browser container not found: {id}"),
                )
                .param("id", id)
            })?;
        let old_name = profile.name.clone();
        if let Some(name) = p["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            profile.name = name.to_string();
        }
        if let Some(color) = p["color"].as_str() {
            profile.color = normalize_browser_color(Some(color));
        }
        if let Some(def) = p["isDefault"].as_bool() {
            profile.is_default = def;
        }
        profile.updated_at = now_ms();
        self.store.save_browser_profile(&profile)?;

        let rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        for rt in rts {
            let matches = rt
                .info
                .lock()
                .unwrap()
                .browser
                .as_ref()
                .is_some_and(|b| b.profile_id == id);
            if matches {
                self.persist_info_best_effort(&rt, |info| {
                    if let Some(b) = &mut info.browser {
                        b.profile_name = profile.name.clone();
                        b.color = profile.color.clone();
                        if info.title == old_name {
                            info.title = profile.name.clone();
                        }
                        true
                    } else {
                        false
                    }
                });
            }
        }
        let count = self.count_profile_consumers().get(id).copied().unwrap_or(0);
        let cdp_size_bytes = crate::browser::dir_size_bytes(&crate::browser::container_dir(id));
        Ok(BrowserProfileView { profile, session_count: count, cdp_size_bytes })
    }

    pub async fn delete_browser_profile(self: &Arc<Self>, id: &str, force: bool) -> Result<()> {
        if !crate::browser::is_safe_profile_id(id) {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
        }
        let total_in_use = self.count_profile_consumers().get(id).copied().unwrap_or(0) as usize;
        let all_rts: Vec<Arc<SessionRt>> = self.sessions.lock().unwrap().values().cloned().collect();
        let browser_parents = self.live_browser_session_ids(&all_rts);
        let mut refs: Vec<String> = Vec::new();
        let mut ai_bound: Vec<Arc<SessionRt>> = Vec::new();
        for rt in all_rts {
            if rt.deleted.load(Ordering::Acquire) {
                continue;
            }
            let i = rt.info.lock().unwrap();
            if i.browser.as_ref().is_some_and(|b| b.profile_id == id) {
                refs.push(i.id.clone());
            } else if !(i.side_chat && i.parent_id.as_ref().is_some_and(|p| browser_parents.contains(p)))
                && i.browser_profile_id.as_deref() == Some(id)
            {
                drop(i);
                ai_bound.push(rt);
            }
        }
        let active_refs = total_in_use.max(refs.len() + ai_bound.len());
        if active_refs > 0 && !force {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "browser.profileInUse",
                format!(
                    "{active_refs} browser session(s) are using this container; delete or switch them first"
                ),
            )
            .param("count", active_refs)
            .into());
        }
        let settings = self.settings.read().unwrap().clone();
        for rt in ai_bound {
            let sid = rt.info.lock().unwrap().id.clone();
            let _ = self.browsers.switch_profile(&sid, None, None, &settings).await;
            self.persist_info_best_effort(&rt, |info| {
                info.browser_profile_id = None;
                true
            });
        }
        self.browsers.close_profile_slots(id).await;
        for sid in refs {
            let _ = self.delete_with_opts(&sid, false);
        }
        self.store.delete_browser_profile(id)?;
        let pid = id.to_string();
        tokio::task::spawn_blocking(move || crate::browser::remove_container_dir(&pid)).await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn update_browser_session(self: &Arc<Self>, sid: &str, p: &Value) -> Result<SessionInfo> {
        self.update_browser_session_for_peer(sid, p, true).await
    }

    pub async fn update_browser_session_for_peer(
        self: &Arc<Self>,
        sid: &str,
        p: &Value,
        local: bool,
    ) -> Result<SessionInfo> {
        let rt = self.get(sid)?;
        let current = rt.info.lock().unwrap().clone();
        if current.tool != ToolKind::Browser {
            return Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into());
        }
        let cur_meta = current
            .browser
            .clone()
            .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
        let requested_engine = match p.get("engine") {
            Some(v) => Some(
                serde_json::from_value::<BrowserEngine>(v.clone())
                    .map_err(|_| AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidEngine", "Invalid browser engine"))?,
            ),
            None => None,
        };
        if !local && requested_engine == Some(BrowserEngine::Native) {
            return Err(AppError::unsupported(
                "browser.remoteNativeUnsupported",
                "Remote hosts only support Host Chrome (CDP) browser mode",
            )
            .into());
        }
        let target_engine = requested_engine.unwrap_or(cur_meta.engine);
        let target_profile_id = p["profileId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cur_meta.profile_id)
            .to_string();
        if !crate::browser::is_safe_profile_id(&target_profile_id) {
            return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.invalidProfileId", "Invalid container ID").into());
        }
        let prof = if target_profile_id != cur_meta.profile_id {
            Some(
                self.store
                    .get_browser_profile(&target_profile_id)?
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::NOT_FOUND,
                            "browser.profileNotFound",
                            format!("Browser container not found: {target_profile_id}"),
                        )
                        .param("id", target_profile_id.clone())
                    })?,
            )
        } else {
            None
        };
        let settings = self.settings.read().unwrap().clone();
        let switching_cdp_profile =
            cur_meta.engine == BrowserEngine::Cdp && target_engine == BrowserEngine::Cdp && target_profile_id != cur_meta.profile_id;
        if switching_cdp_profile {
            self.browsers.close_container_slot(sid).await;
        }
        if target_engine == BrowserEngine::Cdp {
            self.browsers.configure_container(sid, &target_profile_id, &settings)?;
        }

        let new_tabs: Option<Vec<BrowserTabState>> = p
            .get("tabs")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let new_active_tab: Option<Option<String>> = p
            .get("activeTab")
            .map(|v| v.as_str().map(str::to_string));
        let new_persist = p["persist"].as_bool();
        let new_title = p["title"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);

        let updated = self.persist_info(&rt, |info| {
            let Some(b) = &mut info.browser else { return false };
            b.engine = target_engine;
            if let Some(ref prof) = prof {
                b.profile_id = prof.id.clone();
                b.profile_name = prof.name.clone();
                b.color = prof.color.clone();
            }
            if let Some(ref tabs) = new_tabs {
                b.tabs = tabs.clone();
            }
            if let Some(ref at) = new_active_tab {
                b.active_tab = at.clone();
            }
            if let Some(per) = new_persist {
                b.persist = per;
            }
            if let Some(ref t) = new_title {
                info.title = t.clone();
            }
            info.updated_at = now_ms();
            true
        })?;
        if target_engine == BrowserEngine::Native {
            // Persist `Native` before closing the CDP slot so concurrent CDP RPCs are rejected immediately
            // and cannot re-register a stray resident BrowserSession slot during the async close window.
            if cur_meta.engine == BrowserEngine::Cdp || self.browsers.enabled(sid) {
                self.browsers.close_container_slot(sid).await;
            }
        } else if switching_cdp_profile {
            // Re-ensure target profile slot in case a concurrent RPC re-configured the old profile during await
            self.browsers.configure_container(sid, &target_profile_id, &settings)?;
        }
        let needs_copilot_sync =
            target_engine != cur_meta.engine || target_profile_id != cur_meta.profile_id;
        if needs_copilot_sync {
            // Sync child Ask AI side chats only when engine or container identity changed,
            // so saving tabs leaves live tickets and pause state intact.
            let child_ids: Vec<String> = self
                .sessions
                .lock()
                .unwrap()
                .values()
                .filter_map(|child| {
                    let ci = child.info.lock().unwrap();
                    (ci.parent_id.as_deref() == Some(sid) && ci.side_chat).then(|| ci.id.clone())
                })
                .collect();
            for cid in child_ids {
                if let Ok(crt) = self.get(&cid) {
                    let enabled = if target_engine == BrowserEngine::Cdp {
                        self.browsers.configure_shared(&cid, sid, &settings).is_ok()
                    } else {
                        false
                    };
                    let ci_mode = crt.info.lock().unwrap().mode;
                    self.retire_idle_process(&cid, &crt, ci_mode);
                    let next_pid = enabled.then(|| target_profile_id.clone());
                    self.persist_info_best_effort(&crt, |ci| {
                        if ci.browser_use == enabled && ci.browser_profile_id == next_pid {
                            return false;
                        }
                        ci.browser_use = enabled;
                        ci.browser_profile_id = next_pid.clone();
                        true
                    });
                }
            }
        }
        updated.ok_or_else(|| AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into())
    }

    pub async fn browser_session_tabs(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        let info = self.info(sid)?;
        if info.tool != ToolKind::Browser {
            return Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into());
        }
        let meta = info
            .browser
            .as_ref()
            .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
        if meta.engine != BrowserEngine::Cdp {
            return Err(AppError::unsupported(
                "browser.requiresCdpMode",
                "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
            )
            .into());
        }
        let settings = self.settings.read().unwrap().clone();
        self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
        let action = p["action"].as_str().unwrap_or("start");
        match action {
            "start" => {
                self.browsers.start(sid, &settings).await?;
                if p.get("tabs").is_some() {
                    self.browsers.navigate(sid, "syncTabs", p, &settings).await?;
                }
            }
            _ => self.browsers.navigate(sid, action, p, &settings).await?,
        }
        Ok(self.browser_status(Some(sid)))
    }

    pub async fn browser_session_cookies(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        let settings = self.settings.read().unwrap().clone();
        if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return self.browsers.profile_cookies(pid, p, &settings).await;
        }
        if crate::browser::is_panel_view_id(sid) {
            return self.browsers.session_cookies(sid, p, &settings).await;
        }
        let info = self.info(sid)?;
        if info.tool == ToolKind::Browser {
            let meta = info
                .browser
                .as_ref()
                .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
            if meta.engine != BrowserEngine::Cdp {
                return Err(AppError::unsupported(
                    "browser.requiresCdpMode",
                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                )
                .into());
            }
            self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
            return self.browsers.session_cookies(sid, p, &settings).await;
        }
        if self.browsers.enabled(sid) {
            return self.browsers.session_cookies(sid, p, &settings).await;
        }
        Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into())
    }

    pub async fn browser_session_clear_data(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        let cookies = p["cookies"].as_bool().unwrap_or(false);
        let cache = p["cache"].as_bool().unwrap_or(false);
        if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            self.browsers.session_clear_data(sid, pid, cookies, cache).await?;
            return Ok(json!({ "ok": true }));
        }
        if crate::browser::is_panel_view_id(sid) {
            let pid = self.browsers.session_profile_id(sid).ok_or_else(|| {
                AppError::i18n("browser.missingProfileConfig", "Browser view is missing container configuration")
            })?;
            self.browsers.session_clear_data(sid, &pid, cookies, cache).await?;
            return Ok(json!({ "ok": true }));
        }
        let info = self.info(sid)?;
        if info.tool != ToolKind::Browser {
            return Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into());
        }
        let meta = info
            .browser
            .as_ref()
            .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
        self.browsers
            .session_clear_data(sid, &meta.profile_id, cookies, cache)
            .await?;
        Ok(json!({ "ok": true }))
    }

    pub async fn browser_session_downloads(self: &Arc<Self>, sid: &str, p: &Value) -> Result<Value> {
        if let Some(pid) = p["profileId"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return self.browsers.session_downloads(sid, Some(pid), p).await;
        }
        if crate::browser::is_panel_view_id(sid) {
            let pid = self.browsers.session_profile_id(sid);
            return self.browsers.session_downloads(sid, pid.as_deref(), p).await;
        }
        let info = self.info(sid)?;
        if info.tool == ToolKind::Browser {
            let pid = info.browser.as_ref().map(|b| b.profile_id.clone());
            return self.browsers.session_downloads(sid, pid.as_deref(), p).await;
        }
        let pid = self.browsers.session_profile_id(sid);
        self.browsers.session_downloads(sid, pid.as_deref(), p).await
    }

    pub async fn browser_session_devtools(self: &Arc<Self>, sid: &str) -> Result<Value> {
        let settings = self.settings.read().unwrap().clone();
        if crate::browser::is_panel_view_id(sid) {
            return self.browsers.session_devtools(sid, &settings).await;
        }
        let info = self.info(sid)?;
        if info.tool == ToolKind::Browser {
            let meta = info
                .browser
                .as_ref()
                .ok_or_else(|| AppError::i18n("browser.missingProfileConfig", "Browser session is missing container configuration"))?;
            if meta.engine != BrowserEngine::Cdp {
                return Err(AppError::unsupported(
                    "browser.requiresCdpMode",
                    "Browser session is in native WebView mode; switch to Host Chrome (CDP) mode first",
                )
                .into());
            }
            self.browsers.configure_container(sid, &meta.profile_id, &settings)?;
            return self.browsers.session_devtools(sid, &settings).await;
        }
        if self.browsers.enabled(sid) {
            return self.browsers.session_devtools(sid, &settings).await;
        }
        Err(AppError::unsupported("browser.notBrowserSession", "Current session is not a Web Browser session").into())
    }

    pub fn list_browser_bookmarks(&self) -> Result<Vec<BrowserBookmark>> {
        self.store.list_browser_bookmarks()
    }

    pub fn create_browser_bookmark(&self, p: &Value) -> Result<BrowserBookmark> {
        let kind = if p["kind"].as_str() == Some("folder") {
            "folder".to_string()
        } else {
            "bookmark".to_string()
        };
        let parent_id = p["parentId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if kind == "folder" && parent_id.is_some() {
            return Err(AppError::unsupported("browser.bookmarkNoNestedFolders", "Bookmark bar does not support nested folders").into());
        }
        if let Some(ref pid) = parent_id {
            let folder = self
                .store
                .get_browser_bookmark(pid)?
                .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "browser.bookmarkFolderNotFound", "Target bookmark folder not found"))?;
            if folder.kind != "folder" {
                return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.bookmarkParentNotFolder", "Target parent is not a bookmark folder").into());
            }
        }
        let url = if kind == "bookmark" {
            let u = p["url"].as_str().map(str::trim).unwrap_or("");
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "browser.bookmarkInvalidUrl",
                    "Bookmark URL must start with http:// or https://",
                )
                .into());
            }
            u.to_string()
        } else {
            String::new()
        };
        let title = p["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| if kind == "bookmark" { Some(url.clone()) } else { None })
            .ok_or_else(|| AppError::coded(error_codes::INVALID_PARAMS, "browser.bookmarkFolderNameEmpty", "Folder name cannot be empty"))?;

        let existing = self.store.list_browser_bookmarks()?;
        let position = p["position"].as_i64().unwrap_or_else(|| {
            existing
                .iter()
                .filter(|b| b.parent_id == parent_id)
                .map(|b| b.position)
                .max()
                .map_or(0, |m| m + 1)
        });
        let now = now_ms();
        let bm = BrowserBookmark {
            id: format!("bm-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            kind,
            title,
            url,
            parent_id,
            position,
            created_at: now,
            updated_at: now,
        };
        self.store.save_browser_bookmark(&bm)?;
        Ok(bm)
    }

    pub fn update_browser_bookmark(&self, id: &str, p: &Value) -> Result<BrowserBookmark> {
        let id = id.trim();
        let mut bm = self
            .store
            .get_browser_bookmark(id)?
            .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "browser.bookmarkNotFound", "Bookmark not found"))?;
        if let Some(t) = p["title"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            bm.title = t.to_string();
        }
        if bm.kind == "bookmark" {
            if let Some(u) = p["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !(u.starts_with("http://") || u.starts_with("https://")) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.bookmarkInvalidUrl",
                        "Bookmark URL must start with http:// or https://",
                    )
                    .into());
                }
                bm.url = u.to_string();
            }
        }
        if let Some(parent_val) = p.get("parentId") {
            let next_parent = parent_val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if bm.kind == "folder" && next_parent.is_some() {
                return Err(AppError::unsupported("browser.bookmarkNoNestedFolders", "Bookmark bar does not support nested folders").into());
            }
            if let Some(ref pid) = next_parent {
                if *pid == bm.id {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "browser.bookmarkMoveIntoSelf",
                        "Cannot move a bookmark under itself",
                    )
                    .into());
                }
                let folder = self
                    .store
                    .get_browser_bookmark(pid)?
                    .ok_or_else(|| AppError::coded(error_codes::NOT_FOUND, "browser.bookmarkFolderNotFound", "Target bookmark folder not found"))?;
                if folder.kind != "folder" {
                    return Err(AppError::coded(error_codes::INVALID_PARAMS, "browser.bookmarkParentNotFolder", "Target parent is not a bookmark folder").into());
                }
            }
            bm.parent_id = next_parent;
        }
        if let Some(pos) = p["position"].as_i64() {
            bm.position = pos;
        }
        bm.updated_at = now_ms();
        self.store.save_browser_bookmark(&bm)?;
        Ok(bm)
    }

    pub fn delete_browser_bookmark(&self, id: &str) -> Result<()> {
        self.store.delete_browser_bookmark(id.trim())
    }
}

pub(super) fn normalize_browser_color(color: Option<&str>) -> String {
    match color.map(str::trim).unwrap_or("") {
        "blue" | "green" | "orange" | "purple" | "rose" | "teal" => color.unwrap().trim().to_string(),
        _ => "blue".to_string(),
    }
}

pub(super) fn url_host_label(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host = after_scheme.split('/').next().unwrap_or("").trim();
    (!host.is_empty()).then(|| truncate(host, 40))
}
