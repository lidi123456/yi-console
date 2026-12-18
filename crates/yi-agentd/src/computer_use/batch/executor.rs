//! Chat-mode batch desktop observation (`desktop_observe`) and multi-step execution (`desktop_act`).
//!
//! Features:
//! - In-process execution through `Desktop::execute_direct` (zero per-step stdio proxy hops).
//! - Background-first delivery (`delivery_mode: "background"`) on UIA/AX element actions so OS focus
//!   is not stolen and the user's mouse stays free; automatic foreground escalation with explicit
//!   in-chat user confirmation and prior-window focus restoration when background delivery cannot act.
//! - Best-effort session-scoped virtual cursor hints via native `move_cursor` (`cursor_id`).
//! - Smart batch barriers (`look`, `ask`, high-risk confirmation, failure, foreground drift, double-Esc).
//! - Automatic post-batch UIA element diff + compact `<=640px` JPEG screenshot when visual inspection
//!   is requested or UIA state did not change after a write action.

use super::capture::{
    capture_snapshot, diff_elements, format_snapshot_text, ElementDiff, ScreenSnapshot,
    WindowSummary, DEFAULT_MAX_IMAGE_DIM,
};
use super::hook::{self, EmergencyStopSignal, HookGuard, StopTrigger};
use super::safety::{SafetyDecision, SafetyGate};
use super::steps::{parse_steps, BatchAction, LookTarget};
use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use yi_proto::{AppError, EventBody, ImageRef};

/// Local RAII guard that enables physical mouse/keyboard emergency yield ONLY while a single
/// foreground step is executing, resetting to `false` immediately afterward so in-chat confirm
/// clicks, `wait` steps, and subsequent background steps never falsely trigger `HumanInput`.
struct ForegroundYieldGuard(Arc<AtomicBool>);

impl ForegroundYieldGuard {
    fn arm(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Release);
        Self(flag.clone())
    }
}

impl Drop for ForegroundYieldGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Aborts the batch-scoped emergency-stop watcher task on scope exit.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Compare a target `WindowSummary` against a live OS `(window_id, pid)` tuple.
/// Uses strict `window_id` equality whenever both IDs are known so sibling windows of multi-window
/// processes (browsers, editors, Explorer) are never conflated.
pub(crate) fn matches_window(target: &WindowSummary, live: (u64, u32)) -> bool {
    if live.0 != 0 && target.window_id != 0 {
        live.0 == target.window_id
    } else {
        target.pid > 0 && live.1 as u64 == target.pid
    }
}

/// Post-batch observation strategy for `desktop_act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserveMode {
    /// Refresh UIA tree + diff; attach compact JPEG if `look` ran, a step failed, UIA is empty,
    /// or a write action produced zero UIA element changes (visual-only update).
    Auto,
    /// Refresh UIA tree + diff only (no JPEG unless explicit `look` barrier).
    Tree,
    /// Always attach compact `<=max_image_dimension` JPEG + UIA tree + diff.
    Image,
    /// Skip post-batch observation (return step results only).
    None,
}

impl ObserveMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("tree" | "uia") => Self::Tree,
            Some("image" | "screenshot" | "always") => Self::Image,
            Some("none" | "off" | "false") => Self::None,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchStepRecord {
    pub step: u32,
    pub command: String,
    pub mode: String,
    pub status: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Save compact JPEG bytes into `uploads/<sid>/desktop-*.jpg` for timeline thumbnails and file-based
/// MCP image fallback hints, respecting the existing bounded `desktop-` cache.
fn persist_compact_jpeg(sid: &str, jpeg_bytes: &[u8]) -> Option<ImageRef> {
    let id = format!("desktop-{}.jpg", uuid::Uuid::new_v4());
    let path = crate::paths::base_dir().join("uploads").join(sid).join(&id);
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(&path, jpeg_bytes).ok()?;
    crate::computer_use::prune_images(sid, "desktop-");
    Some(ImageRef {
        id,
        mime_type: "image/jpeg".into(),
    })
}

/// Build MCP `tools/call` content blocks (text + optional compact JPEG, honoring agent image fallback).
fn build_mcp_content(
    hub: &crate::hub::Hub,
    sid: &str,
    mut summary_text: String,
    snap: Option<&ScreenSnapshot>,
    saved_image: Option<&ImageRef>,
    mut structured_payload: Value,
) -> Value {
    let saved_path = saved_image.map(|img| {
        crate::paths::base_dir()
            .join("uploads")
            .join(sid)
            .join(&img.id)
    });
    if let Some(ref path) = saved_path {
        let p_str = path.display().to_string();
        summary_text.push_str(&format!("\nSCREENSHOT_FILE: {p_str}"));
        if let Some(obj) = structured_payload.as_object_mut() {
            obj.insert("screenshotPath".into(), json!(p_str));
        }
    }
    let mut content = vec![json!({ "type": "text", "text": summary_text })];
    if let Some(s) = snap {
        if let Some(ref b64) = s.jpeg_b64 {
            let mut fallback_text = None;
            if let (Ok(info), Some(ref path)) = (hub.info(sid), &saved_path) {
                let settings = hub.settings.read().unwrap().clone();
                if let Some(agent) = hub.agents.resolve_session(&info, &settings) {
                    fallback_text = agent.mcp_image_fallback_hint(path, true);
                }
            }
            if let Some(hint) = fallback_text {
                content.push(json!({ "type": "text", "text": hint }));
            } else {
                content.push(json!({
                    "type": "image",
                    "mimeType": "image/jpeg",
                    "data": b64,
                }));
            }
        }
    }
    json!({
        "content": content,
        "structuredContent": structured_payload,
        "isError": false,
    })
}

/// Handle `desktop_observe(window_id?, pid?, title?, include_screenshot?, desktop?, max_image_dimension?)`.
pub async fn execute_observe(
    hub: &crate::hub::Hub,
    sid: &str,
    ticket: &str,
    raw_args: &Value,
) -> Result<Value> {
    let window_id = raw_args.get("window_id").and_then(Value::as_u64);
    let pid = raw_args.get("pid").and_then(Value::as_u64);
    let title = raw_args.get("title").and_then(Value::as_str);
    let want_desktop = raw_args
        .get("desktop")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_screenshot = raw_args
        .get("include_screenshot")
        .and_then(Value::as_bool)
        .unwrap_or(want_desktop);
    let max_dim = raw_args
        .get("max_image_dimension")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(DEFAULT_MAX_IMAGE_DIM);

    // Validate grant BEFORE emitting a `running` timeline event so early errors never leave a stuck card.
    hub.desktop.ensure_active_grant(sid, ticket)?;

    let protected_pids = hub.desktop.protected_pids();
    let action_id = uuid::Uuid::new_v4().to_string();
    let label = title.unwrap_or("").to_string();
    hub.desktop_event(
        sid,
        EventBody::ComputerUse {
            action_id: action_id.clone(),
            tool: "desktop_observe".into(),
            status: "running".into(),
            message: label.clone(),
            duration_ms: 0,
            images: vec![],
        },
    );
    let started = Instant::now();

    let mut snap = match capture_snapshot(
        hub,
        sid,
        ticket,
        window_id,
        pid,
        title,
        include_screenshot,
        want_desktop,
        max_dim,
        &protected_pids,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            hub.desktop_event(
                sid,
                EventBody::ComputerUse {
                    action_id,
                    tool: "desktop_observe".into(),
                    status: "failed".into(),
                    message: format!("{e:#}"),
                    duration_ms: started.elapsed().as_millis() as u64,
                    images: vec![],
                },
            );
            return Err(e);
        }
    };

    // Automatic screenshot fallback for Canvas / WebGL / custom-drawn windows with zero UIA elements.
    if !include_screenshot
        && !want_desktop
        && snap.elements.is_empty()
        && snap.active_window.is_some()
        && snap.jpeg_b64.is_none()
    {
        if let Some(ref w) = snap.active_window {
            if let Ok(with_img) = capture_snapshot(
                hub,
                sid,
                ticket,
                Some(w.window_id),
                Some(w.pid),
                None,
                true,
                false,
                max_dim,
                &protected_pids,
            )
            .await
            {
                snap = with_img;
            }
        }
    }

    hub.desktop.store_session_snapshot(sid, ticket, snap.clone());
    let saved_img = snap
        .jpeg_bytes
        .as_deref()
        .and_then(|bytes| persist_compact_jpeg(sid, bytes));
    let win_title = snap
        .active_window
        .as_ref()
        .map(|w| w.title.clone())
        .unwrap_or(label);

    hub.desktop_event(
        sid,
        EventBody::ComputerUse {
            action_id,
            tool: "desktop_observe".into(),
            status: "completed".into(),
            message: win_title,
            duration_ms: started.elapsed().as_millis() as u64,
            images: saved_img.iter().cloned().collect(),
        },
    );

    let text = format_snapshot_text(&snap, None);
    let structured = json!({
        "window": snap.active_window,
        "elementCount": snap.elements.len(),
        "hasImage": snap.jpeg_b64.is_some(),
        "captureIsDesktop": snap.capture_is_desktop,
        "imageWidth": snap.image_width,
        "imageHeight": snap.image_height,
        "captureId": snap.capture_id,
    });
    Ok(build_mcp_content(
        hub,
        sid,
        text,
        Some(&snap),
        saved_img.as_ref(),
        structured,
    ))
}

/// Handle `desktop_act(window_id?, pid?, title?, steps, observe?, background?, max_image_dimension?)`.
pub async fn execute_act(
    hub: &crate::hub::Hub,
    sid: &str,
    ticket: &str,
    raw_args: &Value,
) -> Result<Value> {
    let steps_val = raw_args
        .get("steps")
        .ok_or_else(|| anyhow!("desktop_act requires `steps`"))?;
    let actions = match parse_steps(steps_val) {
        Ok(list) => list,
        Err(e) => return Ok(crate::mcp::tool_error(&format!("{e}"))),
    };

    let info = hub.info(sid)?;
    let has_write = actions.iter().any(BatchAction::is_write);
    if has_write && info.permission_mode.as_deref() == Some("plan") {
        return Err(AppError::forbidden(
            "computerUse.planModeReadOnly",
            "Desktop input actions are not allowed in read-only plan mode",
        )
        .into());
    }

    let req_window_id = raw_args.get("window_id").and_then(Value::as_u64);
    let req_pid = raw_args.get("pid").and_then(Value::as_u64);
    let req_title = raw_args.get("title").and_then(Value::as_str);
    let observe = ObserveMode::parse(raw_args.get("observe").and_then(Value::as_str));
    let background_first = raw_args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_dim = raw_args
        .get("max_image_dimension")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(DEFAULT_MAX_IMAGE_DIM);

    // Validate grant BEFORE emitting a `running` timeline event so early errors never leave a stuck card.
    hub.desktop.ensure_active_grant(sid, ticket)?;

    let protected_pids = hub.desktop.protected_pids();
    let safety = SafetyGate::new(
        &protected_pids.iter().copied().collect::<Vec<_>>(),
        &[],
    );

    let action_id = uuid::Uuid::new_v4().to_string();
    let started = Instant::now();
    hub.desktop_event(
        sid,
        EventBody::ComputerUse {
            action_id: action_id.clone(),
            tool: "desktop_act".into(),
            status: "running".into(),
            message: format!("{} step(s)", actions.len()),
            duration_ms: 0,
            images: vec![],
        },
    );

    // 1. Obtain initial snapshot for resolving `#eN` aliases, rects, and pre-batch UIA diff.
    let mut snap = match hub.desktop.fresh_session_snapshot(
        sid,
        ticket,
        req_window_id,
        req_pid,
        req_title,
        Duration::from_secs(60),
    ) {
        Some(existing) => existing,
        None => match capture_snapshot(
            hub,
            sid,
            ticket,
            req_window_id,
            req_pid,
            req_title,
            false,
            false,
            max_dim,
            &protected_pids,
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                hub.desktop_event(
                    sid,
                    EventBody::ComputerUse {
                        action_id,
                        tool: "desktop_act".into(),
                        status: "failed".into(),
                        message: format!("{e:#}"),
                        duration_ms: started.elapsed().as_millis() as u64,
                        images: vec![],
                    },
                );
                return Err(e);
            }
        },
    };
    let pre_elements = snap.elements.clone();

    // 2. Install session-bound low-level emergency stop hook + immediate cancel watcher so an
    //    in-flight driver request aborts right away on double-Esc or foreground human input.
    let stop_signal = EmergencyStopSignal::new();
    let foreground_yield = Arc::new(AtomicBool::new(false));
    let hook_guard = HookGuard::install(stop_signal.clone(), foreground_yield.clone());
    let _stop_watcher = {
        let sig = stop_signal.clone();
        let pause_handle = hub.desktop.emergency_pause_handle();
        let sid_owned = sid.to_string();
        AbortOnDrop(tokio::spawn(async move {
            sig.notified().await;
            hook::release_stuck_modifiers();
            // Atomically pause the session grant AND bump its cancel counter so no queued or
            // follow-up `execute_direct` call can slip through after emergency stop fires.
            pause_handle.pause_now(&sid_owned);
        }))
    };

    let mut records: Vec<BatchStepRecord> = Vec::with_capacity(actions.len());
    let mut look_target: Option<LookTarget> = None;
    let mut stopped_reason: Option<String> = None;
    let mut had_write = false;
    let mut had_failure = false;
    let mut used_foreground = false;
    let mut foreground_approved = false;
    let mut saved_prev_fg: Option<(u64, u32)> = None;

    for (idx, act) in actions.iter().enumerate() {
        let step_num = (idx as u32) + 1;
        let step_start = Instant::now();

        if stop_signal.is_stopped() {
            let trigger = stop_signal.trigger();
            stopped_reason = Some(trigger.as_str().to_string());
            break;
        }
        if hub.desktop.ensure_active_grant(sid, ticket).is_err() {
            stopped_reason = Some("grant_paused_or_revoked".into());
            break;
        }

        // Barriers & pure control steps
        match act {
            BatchAction::Look { target } => {
                look_target = Some(target.clone());
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: "observe".into(),
                    status: "completed".into(),
                    duration_ms: 0,
                    detail: Some("Requested fresh visual observation".into()),
                });
                break;
            }
            BatchAction::Wait { ms } => {
                let dur = Duration::from_millis(*ms);
                tokio::select! {
                    biased;
                    _ = stop_signal.notified() => {
                        stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                        break;
                    }
                    _ = tokio::time::sleep(dur) => {}
                }
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: "wait".into(),
                    status: "completed".into(),
                    duration_ms: step_start.elapsed().as_millis() as u64,
                    detail: None,
                });
                continue;
            }
            BatchAction::AskUser { message } => {
                let approved = hub
                    .desktop
                    .request_in_chat_confirm(
                        hub,
                        sid,
                        "user_prompt",
                        &act.summary(),
                        message,
                        &stop_signal,
                    )
                    .await
                    .unwrap_or(false);
                if stop_signal.is_stopped() {
                    stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                    break;
                }
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: "confirm".into(),
                    status: if approved { "approved" } else { "rejected" }.into(),
                    duration_ms: step_start.elapsed().as_millis() as u64,
                    detail: Some(message.clone()),
                });
                if !approved {
                    stopped_reason = Some("user_rejected".into());
                    break;
                }
                continue;
            }
            _ => {}
        }

        // Safety gate check (self-protection, forbidden hotkeys, high-risk confirmation)
        match safety.evaluate(act, &snap) {
            SafetyDecision::Allow => {}
            SafetyDecision::Deny { reason, .. } => {
                had_failure = true;
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: "blocked".into(),
                    status: "denied".into(),
                    duration_ms: 0,
                    detail: Some(reason),
                });
                break;
            }
            SafetyDecision::RequireConfirm { risk_class, summary } => {
                let approved = hub
                    .desktop
                    .request_in_chat_confirm(
                        hub,
                        sid,
                        &risk_class,
                        &act.summary(),
                        &summary,
                        &stop_signal,
                    )
                    .await
                    .unwrap_or(false);
                if stop_signal.is_stopped() {
                    stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                    break;
                }
                if !approved {
                    records.push(BatchStepRecord {
                        step: step_num,
                        command: act.summary(),
                        mode: "confirm".into(),
                        status: "rejected".into(),
                        duration_ms: step_start.elapsed().as_millis() as u64,
                        detail: Some(format!("User rejected high-risk action ({risk_class}): {summary}")),
                    });
                    stopped_reason = Some("high_risk_rejected".into());
                    break;
                }
            }
        }

        if stop_signal.is_stopped() {
            stopped_reason = Some(stop_signal.trigger().as_str().to_string());
            break;
        }

        let try_background = background_first && act.supports_background_delivery();

        // Phase 4: Best-effort virtual cursor hint via native `move_cursor` before element/point actions.
        maybe_move_virtual_cursor(hub, sid, ticket, act, &snap).await;

        // Re-check emergency stop after async `move_cursor` so an Esc pressed during cursor move
        // never slips into the subsequent background or foreground write action.
        if stop_signal.is_stopped() {
            stopped_reason = Some(stop_signal.trigger().as_str().to_string());
            break;
        }

        had_write = true;
        let mut step_mode = if try_background { "background" } else { "foreground" };
        let mut step_res: Result<(String, Option<String>)> = if try_background {
            execute_single_action(hub, sid, ticket, act, &snap, true).await
        } else {
            Err(anyhow!("needs_foreground"))
        };

        // Background-first -> automatic foreground escalation with explicit in-chat user confirmation.
        let needs_fg = match &step_res {
            Ok((st, detail)) => {
                !try_background
                    || (st == "failed"
                        && is_background_unsupported_hint(detail.as_deref().unwrap_or("")))
            }
            Err(e) => {
                let msg = format!("{e:#}");
                !try_background || is_background_unsupported_hint(&msg)
            }
        };

        if stop_signal.is_stopped() {
            stopped_reason = Some(stop_signal.trigger().as_str().to_string());
            break;
        }

        if needs_fg {
            step_mode = "foreground";
            let is_window_switch =
                matches!(act, BatchAction::FocusWindow { .. } | BatchAction::LaunchApp { .. });
            // Omit target window for full-desktop coordinate actions so we never `bring_to_front`
            // an unrelated window over the target desktop region or trigger false drift aborts.
            let target_win = foreground_escalation_target(&snap, act).cloned();
            let live_fg = hook::foreground_window_info();
            let already_fg = match (&target_win, live_fg) {
                (Some(w), Some(live)) => matches_window(w, live),
                _ => false,
            };

            if !already_fg && !foreground_approved && !is_window_switch {
                let prompt = if let Some(ref w) = target_win {
                    format!(
                        "Window \"{}\" requires brief foreground focus for `{}`. Temporarily bring it to front and restore your previous window afterward?",
                        w.title,
                        act.summary()
                    )
                } else {
                    format!(
                        "Desktop coordinate action `{}` requires brief foreground input. Allow temporary foreground input and restore your previous window afterward?",
                        act.summary()
                    )
                };
                // `foreground_yield` is strictly `false` here so clicking "Allow" in chat never trips `HumanInput`.
                let approved = hub
                    .desktop
                    .request_in_chat_confirm(
                        hub,
                        sid,
                        "foreground_focus",
                        &act.summary(),
                        &prompt,
                        &stop_signal,
                    )
                    .await
                    .unwrap_or(false);
                if stop_signal.is_stopped() {
                    stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                    break;
                }
                if !approved {
                    records.push(BatchStepRecord {
                        step: step_num,
                        command: act.summary(),
                        mode: "foreground".into(),
                        status: "rejected".into(),
                        duration_ms: step_start.elapsed().as_millis() as u64,
                        detail: Some("User declined temporary foreground focus switch".into()),
                    });
                    stopped_reason = Some("foreground_rejected".into());
                    break;
                }
                foreground_approved = true;
                if saved_prev_fg.is_none() {
                    saved_prev_fg = live_fg;
                }
                if let Some(ref w) = target_win {
                    let _focus_yield = ForegroundYieldGuard::arm(&foreground_yield);
                    let mut focus_args = Map::new();
                    focus_args.insert("pid".into(), json!(w.pid));
                    focus_args.insert("window_id".into(), json!(w.window_id));
                    let _ = hub
                        .desktop
                        .execute_direct(hub, sid, ticket, "bring_to_front", focus_args)
                        .await;
                    tokio::select! {
                        biased;
                        _ = stop_signal.notified() => {
                            stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                            break;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                    }
                }
            } else if already_fg && !foreground_approved {
                // Target is already the user's active window; check foreground drift for subsequent steps.
                foreground_approved = true;
            }

            if stop_signal.is_stopped() {
                stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                break;
            }

            // Skip elevation check for `FocusWindow` / `LaunchApp` so switching away from an elevated terminal works.
            if !is_window_switch && hook::is_foreground_elevated() {
                had_failure = true;
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: "foreground".into(),
                    status: "failed".into(),
                    duration_ms: step_start.elapsed().as_millis() as u64,
                    detail: Some("Foreground window is elevated (Administrator); cannot automate across UIPI boundary".into()),
                });
                break;
            }

            // Secondary live self-protection check AFTER foreground switch, right before foreground input.
            if let Some(SafetyDecision::Deny { reason, .. }) =
                safety.check_live_foreground_before_input(act, &snap)
            {
                had_failure = true;
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: "blocked".into(),
                    status: "denied".into(),
                    duration_ms: step_start.elapsed().as_millis() as u64,
                    detail: Some(reason),
                });
                break;
            }

            // Guard against foreground window drift before non-UIA foreground input (strict window_id match).
            if !act.supports_background_delivery() && !is_window_switch {
                if let (Some(ref w), Some(live)) = (&target_win, hook::foreground_window_info()) {
                    if !matches_window(w, live) {
                        had_failure = true;
                        records.push(BatchStepRecord {
                            step: step_num,
                            command: act.summary(),
                            mode: "foreground".into(),
                            status: "aborted".into(),
                            duration_ms: step_start.elapsed().as_millis() as u64,
                            detail: Some(format!(
                                "Foreground window drifted away from \"{}\" before foreground input",
                                w.title
                            )),
                        });
                        stopped_reason = Some("foreground_drift".into());
                        break;
                    }
                }
            }

            // Arm physical mouse/keyboard yield ONLY for the duration of this single foreground action.
            used_foreground = true;
            let _fg_yield = ForegroundYieldGuard::arm(&foreground_yield);
            step_res = execute_single_action(hub, sid, ticket, act, &snap, false).await;
            drop(_fg_yield);
            if stop_signal.is_stopped() {
                stopped_reason = Some(stop_signal.trigger().as_str().to_string());
                break;
            }
        }

        match step_res {
            Ok((status, detail)) => {
                let failed = status == "failed";
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: step_mode.into(),
                    status,
                    duration_ms: step_start.elapsed().as_millis() as u64,
                    detail,
                });
                if failed {
                    had_failure = true;
                    break;
                }
                // After launching or focusing a different window, refresh target snapshot cleanly.
                if matches!(act, BatchAction::FocusWindow { .. } | BatchAction::LaunchApp { .. }) {
                    let next_title = match act {
                        BatchAction::FocusWindow { query } => Some(query.as_str()),
                        BatchAction::LaunchApp { name } => Some(name.as_str()),
                        _ => None,
                    };
                    if let Ok(fresh) = capture_snapshot(
                        hub,
                        sid,
                        ticket,
                        None,
                        None,
                        next_title,
                        false,
                        false,
                        max_dim,
                        &protected_pids,
                    )
                    .await
                    {
                        snap = fresh;
                    }
                }
            }
            Err(e) => {
                had_failure = true;
                records.push(BatchStepRecord {
                    step: step_num,
                    command: act.summary(),
                    mode: step_mode.into(),
                    status: "failed".into(),
                    duration_ms: step_start.elapsed().as_millis() as u64,
                    detail: Some(format!("{e:#}")),
                });
                break;
            }
        }
    }

    // 3. Guaranteed watcher & hook teardown, modifier key release, and conditional focus restore.
    drop(_stop_watcher);
    drop(hook_guard);
    if stop_signal.is_stopped() {
        let trigger = stop_signal.trigger();
        if trigger != StopTrigger::None {
            stopped_reason.get_or_insert_with(|| trigger.as_str().to_string());
        }
        hook::release_stuck_modifiers();
        if trigger == StopTrigger::DoubleEscape || trigger == StopTrigger::HumanInput {
            hub.desktop
                .emergency_stop_session(hub, sid, trigger.as_str());
        }
    }
    // Restore the user's prior foreground window ONLY when the batch finished cleanly without
    // emergency stop, user takeover, or foreground drift (never yank focus away from the user).
    if stopped_reason.is_none() && !stop_signal.is_stopped() {
        if let Some((prev_wid, prev_pid)) = saved_prev_fg {
            hook::restore_foreground_window(prev_wid, prev_pid);
            #[cfg(target_os = "macos")]
            if prev_pid > 0 {
                let mut restore_args = Map::new();
                restore_args.insert("pid".into(), json!(prev_pid));
                let _ = hub
                    .desktop
                    .execute_direct(hub, sid, ticket, "bring_to_front", restore_args)
                    .await;
            }
        }
    }

    // 4. Automatic post-batch observation + UIA element diff + compact JPEG when needed.
    let mut post_snap: Option<ScreenSnapshot> = None;
    let mut post_diff: Option<ElementDiff> = None;
    let emergency_stopped = stop_signal.is_stopped();

    if !emergency_stopped && observe != ObserveMode::None {
        let pure_desktop_batch = snap.capture_is_desktop
            && snap.active_window.is_none()
            && req_window_id.is_none()
            && req_pid.is_none()
            && req_title.is_none();
        let want_desktop_img = matches!(look_target, Some(LookTarget::Screen)) || pure_desktop_batch;
        let want_img_upfront = observe == ObserveMode::Image
            || look_target.is_some()
            || had_failure
            || want_desktop_img;
        let (target_wid, target_pid, target_title) = if want_desktop_img {
            (None, None, None)
        } else {
            (
                snap.active_window.as_ref().map(|w| w.window_id).or(req_window_id),
                snap.active_window.as_ref().map(|w| w.pid).or(req_pid),
                req_title,
            )
        };

        if let Ok(mut after) = capture_snapshot(
            hub,
            sid,
            ticket,
            target_wid,
            target_pid,
            target_title,
            want_img_upfront,
            want_desktop_img,
            max_dim,
            &protected_pids,
        )
        .await
        {
            let diff = diff_elements(&pre_elements, &after.elements);
            // In Auto mode: if UIA tree didn't expose any change after a write action (or tree is empty),
            // automatically attach a compact <=640px JPEG so pixel-only updates are never missed.
            if observe == ObserveMode::Auto
                && !want_img_upfront
                && after.jpeg_b64.is_none()
                && (after.elements.is_empty() || (had_write && diff.is_empty()))
            {
                if let Ok(with_img) = capture_snapshot(
                    hub,
                    sid,
                    ticket,
                    target_wid,
                    target_pid,
                    target_title,
                    true,
                    false,
                    max_dim,
                    &protected_pids,
                )
                .await
                {
                    after = with_img;
                }
            }
            hub.desktop.store_session_snapshot(sid, ticket, after.clone());
            post_diff = Some(diff);
            post_snap = Some(after);
        }
    }

    let saved_img = post_snap
        .as_ref()
        .and_then(|s| s.jpeg_bytes.as_deref())
        .and_then(|bytes| persist_compact_jpeg(sid, bytes));

    let overall_status = if emergency_stopped {
        "stopped"
    } else if had_failure {
        "failed"
    } else {
        "completed"
    };
    let delivery_label = if used_foreground { "foreground" } else { "background" };
    let win_title = post_snap
        .as_ref()
        .and_then(|s| s.active_window.as_ref())
        .or(snap.active_window.as_ref())
        .map(|w| w.title.as_str())
        .unwrap_or("");
    let event_msg = if win_title.is_empty() {
        format!("{} step(s) ({delivery_label})", records.len())
    } else {
        format!("{win_title} · {} step(s) ({delivery_label})", records.len())
    };
    hub.desktop_event(
        sid,
        EventBody::ComputerUse {
            action_id,
            tool: "desktop_act".into(),
            status: overall_status.into(),
            message: event_msg,
            duration_ms: started.elapsed().as_millis() as u64,
            images: saved_img.iter().cloned().collect(),
        },
    );

    // Format concise report + post-batch UIA state & diff for the model
    let mut text = String::with_capacity(2048);
    text.push_str(&format!(
        "BATCH RESULT: {}/{} step(s) ({delivery_label}, {}ms)\n",
        records.len(),
        actions.len(),
        started.elapsed().as_millis()
    ));
    for r in &records {
        text.push_str(&format!(
            "- #{}: {} [{}] => {} ({}ms)",
            r.step, r.command, r.mode, r.status, r.duration_ms
        ));
        if let Some(ref d) = r.detail {
            text.push_str(&format!(" — {d}"));
        }
        text.push('\n');
    }
    if let Some(ref why) = stopped_reason {
        text.push_str(&format!("STOPPED_EARLY: {why}\n"));
    }
    if let Some(ref after) = post_snap {
        text.push('\n');
        text.push_str(&format_snapshot_text(after, post_diff.as_ref()));
    }

    let structured = json!({
        "status": overall_status,
        "delivery": delivery_label,
        "executedSteps": records,
        "stoppedReason": stopped_reason,
        "durationMs": started.elapsed().as_millis() as u64,
        "window": post_snap.as_ref().and_then(|s| s.active_window.as_ref()).or(snap.active_window.as_ref()),
        "hasImage": post_snap.as_ref().is_some_and(|s| s.jpeg_b64.is_some()),
        "elementCount": post_snap.as_ref().map(|s| s.elements.len()).unwrap_or(0),
    });
    Ok(build_mcp_content(
        hub,
        sid,
        text,
        post_snap.as_ref(),
        saved_img.as_ref(),
        structured,
    ))
}

fn is_background_unsupported_hint(msg: &str) -> bool {
    let l = msg.to_ascii_lowercase();
    l.contains("needs_foreground")
        || l.contains("foreground")
        || l.contains("not supported in background")
        || l.contains("background") && (l.contains("unsupported") || l.contains("refused") || l.contains("failed"))
        || l.contains("focus")
}

/// Best-effort session-scoped virtual cursor feedback via `cua-driver`'s native `move_cursor`.
/// Never fails or delays the batch if unsupported on the current platform/driver.
async fn maybe_move_virtual_cursor(
    hub: &crate::hub::Hub,
    sid: &str,
    ticket: &str,
    act: &BatchAction,
    snap: &ScreenSnapshot,
) {
    let pt: Option<(f64, f64)> = match act {
        BatchAction::ClickElement { alias }
        | BatchAction::DoubleClickElement { alias }
        | BatchAction::RightClickElement { alias }
        | BatchAction::SetValue { alias, .. }
        | BatchAction::TypeText { alias: Some(alias), .. } => snap
            .find_element(alias)
            .and_then(|e| e.rect.as_ref())
            .map(|r| (r.x as f64 + r.width as f64 * 0.5, r.y as f64 + r.height as f64 * 0.5)),
        BatchAction::ClickPoint { x, y }
        | BatchAction::DoubleClickPoint { x, y }
        | BatchAction::RightClickPoint { x, y } => Some(if let Some(ref f) = snap.frame {
            f.image_to_screen(*x, *y)
        } else {
            (*x, *y)
        }),
        _ => None,
    };
    let Some((x, y)) = pt else {
        return;
    };
    let mut args = Map::new();
    args.insert("x".into(), json!(x.round() as i32));
    args.insert("y".into(), json!(y.round() as i32));
    args.insert("scope".into(), json!("desktop"));
    args.insert("cursor_id".into(), json!(format!("yi-{sid}")));
    let _ = hub
        .desktop
        .execute_direct_if_running(
            hub,
            sid,
            ticket,
            "move_cursor",
            args,
            Duration::from_millis(500),
        )
        .await;
}

/// True if `act` targets screen/capture coordinates rather than a UIA element token or window handle.
pub(crate) fn is_coordinate_action(act: &BatchAction) -> bool {
    matches!(
        act,
        BatchAction::ClickPoint { .. }
            | BatchAction::DoubleClickPoint { .. }
            | BatchAction::RightClickPoint { .. }
            | BatchAction::Drag { .. }
            | BatchAction::Scroll {
                alias: None,
                x: Some(_),
                y: Some(_),
                ..
            }
    )
}

/// Resolve which window (if any) foreground escalation should `bring_to_front` and monitor for drift.
/// Full-desktop coordinate actions return `None` so an unrelated `active_window` is never raised.
pub(crate) fn foreground_escalation_target<'a>(
    snap: &'a ScreenSnapshot,
    act: &BatchAction,
) -> Option<&'a WindowSummary> {
    if snap.capture_is_desktop && is_coordinate_action(act) {
        None
    } else {
        snap.active_window.as_ref()
    }
}

/// Build the native driver tool name and JSON arguments for one `BatchAction`.
/// Returns `Ok(None)` for pure control barriers (`Wait` / `Look` / `AskUser`).
pub(crate) fn build_driver_action_args(
    act: &BatchAction,
    snap: &ScreenSnapshot,
    background: bool,
) -> Result<Option<(&'static str, Map<String, Value>)>> {
    let delivery = if background { "background" } else { "foreground" };
    let mut args = Map::new();
    let tool: &'static str = match act {
        BatchAction::ClickElement { alias } => {
            let el = snap
                .find_element(alias)
                .ok_or_else(|| anyhow!("unknown element alias `{alias}` (call desktop_observe first)"))?;
            args.insert("pid".into(), json!(el.pid));
            args.insert("window_id".into(), json!(el.window_id));
            args.insert("element_token".into(), json!(el.token));
            args.insert("delivery_mode".into(), json!(delivery));
            "click"
        }
        BatchAction::DoubleClickElement { alias } => {
            let el = snap
                .find_element(alias)
                .ok_or_else(|| anyhow!("unknown element alias `{alias}`"))?;
            args.insert("pid".into(), json!(el.pid));
            args.insert("window_id".into(), json!(el.window_id));
            args.insert("element_token".into(), json!(el.token));
            args.insert("delivery_mode".into(), json!(delivery));
            "double_click"
        }
        BatchAction::RightClickElement { alias } => {
            let el = snap
                .find_element(alias)
                .ok_or_else(|| anyhow!("unknown element alias `{alias}`"))?;
            args.insert("pid".into(), json!(el.pid));
            args.insert("window_id".into(), json!(el.window_id));
            args.insert("element_token".into(), json!(el.token));
            args.insert("delivery_mode".into(), json!(delivery));
            "right_click"
        }
        BatchAction::ClickPoint { x, y } => {
            populate_point_args(&mut args, snap, *x, *y, delivery);
            "click"
        }
        BatchAction::DoubleClickPoint { x, y } => {
            populate_point_args(&mut args, snap, *x, *y, delivery);
            "double_click"
        }
        BatchAction::RightClickPoint { x, y } => {
            populate_point_args(&mut args, snap, *x, *y, delivery);
            "right_click"
        }
        BatchAction::SetValue { alias, value } => {
            let el = snap
                .find_element(alias)
                .ok_or_else(|| anyhow!("unknown element alias `{alias}`"))?;
            args.insert("pid".into(), json!(el.pid));
            args.insert("window_id".into(), json!(el.window_id));
            args.insert("element_token".into(), json!(el.token));
            args.insert("value".into(), json!(value));
            if !background {
                args.insert("delivery_mode".into(), json!("foreground"));
            }
            "set_value"
        }
        BatchAction::TypeText { text, alias } => {
            if let Some(a) = alias {
                let el = snap
                    .find_element(a)
                    .ok_or_else(|| anyhow!("unknown element alias `{a}`"))?;
                args.insert("pid".into(), json!(el.pid));
                args.insert("window_id".into(), json!(el.window_id));
                args.insert("element_token".into(), json!(el.token));
            } else if let Some(ref w) = snap.active_window {
                args.insert("pid".into(), json!(w.pid));
                args.insert("window_id".into(), json!(w.window_id));
            }
            args.insert("text".into(), json!(text));
            args.insert("delivery_mode".into(), json!(delivery));
            "type_text"
        }
        BatchAction::PressKey { key } => {
            if let Some(ref w) = snap.active_window {
                args.insert("pid".into(), json!(w.pid));
                args.insert("window_id".into(), json!(w.window_id));
            }
            args.insert("key".into(), json!(key));
            args.insert("delivery_mode".into(), json!(delivery));
            "press_key"
        }
        BatchAction::Hotkey { keys } => {
            if let Some(ref w) = snap.active_window {
                args.insert("pid".into(), json!(w.pid));
                args.insert("window_id".into(), json!(w.window_id));
            }
            args.insert("keys".into(), json!(keys));
            args.insert("delivery_mode".into(), json!(delivery));
            "hotkey"
        }
        BatchAction::Scroll { dx, dy, alias, x, y } => {
            let desktop_coord_scroll =
                alias.is_none() && x.is_some() && y.is_some() && snap.capture_is_desktop;
            if let Some(a) = alias {
                let el = snap
                    .find_element(a)
                    .ok_or_else(|| anyhow!("unknown element alias `{a}`"))?;
                args.insert("pid".into(), json!(el.pid));
                args.insert("window_id".into(), json!(el.window_id));
                args.insert("element_token".into(), json!(el.token));
            } else if !desktop_coord_scroll {
                if let Some(ref w) = snap.active_window {
                    args.insert("pid".into(), json!(w.pid));
                    args.insert("window_id".into(), json!(w.window_id));
                }
            }
            args.insert("delta_x".into(), json!(dx));
            args.insert("delta_y".into(), json!(dy));
            if let (Some(ix), Some(iy)) = (x, y) {
                let (cx, cy) = map_driver_point(snap, *ix, *iy);
                args.insert("x".into(), json!(cx.round() as i32));
                args.insert("y".into(), json!(cy.round() as i32));
                if let Some(ref cid) = snap.capture_id {
                    args.insert("capture_id".into(), json!(cid));
                }
            }
            args.insert("delivery_mode".into(), json!(delivery));
            "scroll"
        }
        BatchAction::Drag { x1, y1, x2, y2 } => {
            let (cx1, cy1) = map_driver_point(snap, *x1, *y1);
            let (cx2, cy2) = map_driver_point(snap, *x2, *y2);
            if !snap.capture_is_desktop {
                if let Some(ref w) = snap.active_window {
                    args.insert("pid".into(), json!(w.pid));
                    args.insert("window_id".into(), json!(w.window_id));
                }
            }
            if let Some(ref cid) = snap.capture_id {
                args.insert("capture_id".into(), json!(cid));
            }
            args.insert("from_x".into(), json!(cx1.round() as i32));
            args.insert("from_y".into(), json!(cy1.round() as i32));
            args.insert("to_x".into(), json!(cx2.round() as i32));
            args.insert("to_y".into(), json!(cy2.round() as i32));
            args.insert("delivery_mode".into(), json!(delivery));
            "drag"
        }
        BatchAction::InvokeMenu { path } => {
            let w = snap
                .active_window
                .as_ref()
                .ok_or_else(|| anyhow!("no target window for invoke_menu"))?;
            args.insert("pid".into(), json!(w.pid));
            args.insert("window_id".into(), json!(w.window_id));
            args.insert("path".into(), json!(path));
            "invoke_menu"
        }
        BatchAction::FocusWindow { query } => {
            let win = snap
                .find_window_by_query(query)
                .ok_or_else(|| anyhow!("no open window matching `{query}`"))?;
            args.insert("pid".into(), json!(win.pid));
            args.insert("window_id".into(), json!(win.window_id));
            "bring_to_front"
        }
        BatchAction::LaunchApp { name } => {
            args.insert("name".into(), json!(name));
            "launch_app"
        }
        BatchAction::Wait { .. } | BatchAction::Look { .. } | BatchAction::AskUser { .. } => {
            return Ok(None);
        }
    };
    Ok(Some((tool, args)))
}

/// Dispatch one parsed `BatchAction` through `Desktop::execute_direct`.
async fn execute_single_action(
    hub: &crate::hub::Hub,
    sid: &str,
    ticket: &str,
    act: &BatchAction,
    snap: &ScreenSnapshot,
    background: bool,
) -> Result<(String, Option<String>)> {
    let Some((tool, args)) = build_driver_action_args(act, snap, background)? else {
        return Ok(("completed".into(), None));
    };

    let resp = hub
        .desktop
        .execute_direct(hub, sid, ticket, tool, args)
        .await?;
    let status = crate::computer_use::classify_outcome(&resp).to_string();
    let detail = if status == "failed" {
        extract_error_detail(&resp)
    } else {
        None
    };
    Ok((status, detail))
}

fn populate_point_args(
    args: &mut Map<String, Value>,
    snap: &ScreenSnapshot,
    ix: f64,
    iy: f64,
    delivery: &str,
) {
    let (cx, cy) = map_driver_point(snap, ix, iy);
    if !snap.capture_is_desktop {
        if let Some(ref w) = snap.active_window {
            args.insert("pid".into(), json!(w.pid));
            args.insert("window_id".into(), json!(w.window_id));
        }
    }
    if let Some(ref cid) = snap.capture_id {
        args.insert("capture_id".into(), json!(cid));
    }
    args.insert("x".into(), json!(cx.round() as i32));
    args.insert("y".into(), json!(cy.round() as i32));
    args.insert("delivery_mode".into(), json!(delivery));
}

/// Map model image coordinates for native driver actions:
/// - When `capture_id` is present, the driver expects pixel coordinates relative to that capture
///   (`image_to_capture`: scale only from compressed JPEG size back to driver raw capture size).
/// - Without `capture_id`, fall back to virtual desktop coordinates (`image_to_screen`).
pub(crate) fn map_driver_point(snap: &ScreenSnapshot, x: f64, y: f64) -> (f64, f64) {
    if let Some(ref f) = snap.frame {
        if snap.capture_id.is_some() {
            f.image_to_capture(x, y)
        } else {
            f.image_to_screen(x, y)
        }
    } else {
        (x, y)
    }
}

fn extract_error_detail(resp: &Value) -> Option<String> {
    for item in resp["content"].as_array().into_iter().flatten() {
        if let Some(t) = item["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(t.chars().take(200).collect());
        }
    }
    None
}
