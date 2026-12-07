//! Built-in Rust connectors shipped inside `yi-agentd`:
//! - `schedule` (local 5-field cron triggers)
//! - `system-events` (watch non-Bot AI sessions for turnEnd / error / pending transitions)
//! - `app-channel` (singleton `"app"` notification channel that emits `bots.notify` to UI clients)

pub mod cron;

use crate::ycp::protocol::{EventContent, InboxEvent, LocalizedText, RoutingInfo, Sender, ThreadInfo};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use yi_proto::{error_codes, AppError};

pub const SCHEDULE: &str = "schedule";
pub const CRON_LEGACY: &str = "cron";
pub const SYSTEM_EVENTS: &str = "system-events";
pub const SESSION_EVENTS_LEGACY: &str = "session-events";
pub const APP_CHANNEL: &str = "app-channel";
pub const APP_INSTANCE: &str = "app";

pub fn is_system_connector(connector_id: &str) -> bool {
    matches!(
        connector_id,
        SCHEDULE | CRON_LEGACY | SYSTEM_EVENTS | SESSION_EVENTS_LEGACY
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinSpec {
    pub id: String,
    pub name: LocalizedText,
    pub description: LocalizedText,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub icon: String,
    pub capabilities: Vec<String>,
    pub config: Value,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub singleton: bool,
}

pub fn specs() -> Vec<BuiltinSpec> {
    vec![
        BuiltinSpec {
            id: SCHEDULE.into(),
            name: LocalizedText {
                zh: "Schedule".into(),
                en: "Schedule".into(),
            },
            description: LocalizedText {
                zh: "Fires on a local 5-field cron schedule with a standing instruction".into(),
                en: "Fires on a local 5-field cron schedule with a standing instruction".into(),
            },
            category: "automation".into(),
            icon: "schedule".into(),
            capabilities: vec!["inbox".into()],
            config: json!({
                "type": "object",
                "required": ["schedule", "text"],
                "properties": {
                    "schedule": {
                        "type": "string",
                        "title": "Cron schedule",
                        "description": "minute hour day month weekday, e.g. 0 9 * * 1-5",
                        "x-ui": "cron"
                    },
                    "text": {
                        "type": "string",
                        "title": "Instruction",
                        "x-ui": "textarea"
                    }
                }
            }),
            prompt: Some("Scheduled events: treat the instruction as an explicit request from the owner for this time slot.".into()),
            singleton: false,
        },
        BuiltinSpec {
            id: SYSTEM_EVENTS.into(),
            name: LocalizedText {
                zh: "Session events".into(),
                en: "Session events".into(),
            },
            description: LocalizedText {
                zh: "Watches non-Bot sessions on this machine for turnEnd, error, or pending transitions".into(),
                en: "Watches non-Bot sessions on this machine for turnEnd, error, or pending transitions".into(),
            },
            category: "automation".into(),
            icon: "system-events".into(),
            capabilities: vec!["inbox".into()],
            config: json!({
                "type": "object",
                "properties": {
                    "match": {
                        "type": "string",
                        "title": "Title contains",
                        "description": "Empty matches all non-Bot sessions"
                    },
                    "on": {
                        "type": "array",
                        "title": "When",
                        "items": { "enum": ["turnEnd", "error", "pending"] },
                        "default": ["error", "pending"],
                        "x-ui": "checks"
                    }
                }
            }),
            prompt: Some("System session events report state transitions of other sessions on this computer.".into()),
            singleton: false,
        },
        BuiltinSpec {
            id: APP_CHANNEL.into(),
            name: LocalizedText {
                zh: "App notifications".into(),
                en: "App notifications".into(),
            },
            description: LocalizedText {
                zh: "Shows notifications and confirmation cards in the desktop, mobile, and web UI".into(),
                en: "Shows notifications and confirmation cards in the desktop, mobile, and web UI".into(),
            },
            category: "messaging".into(),
            icon: "app-channel".into(),
            capabilities: vec!["outbox".into(), "outbox.interactive".into()],
            config: json!({"type": "object", "properties": {}}),
            prompt: None,
            singleton: true,
        },
    ]
}

pub fn validate_builtin_config(connector_id: &str, config: &Value) -> Result<()> {
    match connector_id {
        SCHEDULE | CRON_LEGACY => {
            let sched = config["schedule"].as_str().unwrap_or("").trim();
            let text = config["text"].as_str().unwrap_or("").trim();
            if sched.is_empty() || text.is_empty() {
                let missing = if sched.is_empty() { "schedule" } else { "text" };
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.configMissingField",
                    "Schedule and instruction text are required",
                )
                .param("key", missing)
                .into());
            }
            cron::Cron::parse(sched)?;
            Ok(())
        }
        SYSTEM_EVENTS | SESSION_EVENTS_LEGACY | APP_CHANNEL => Ok(()),
        other => Err(AppError::coded(
            error_codes::NOT_FOUND,
            "connector.notFound",
            format!("Unknown built-in connector: {other}"),
        )
        .param("id", other)
        .into()),
    }
}

pub type EmitFn = Arc<dyn Fn(String, InboxEvent) + Send + Sync>;

pub enum BuiltinHandle {
    Schedule { task: tokio::task::JoinHandle<()> },
    SystemEvents { config: Value, last: Mutex<HashMap<String, (String, bool)>> },
    AppChannel,
}

impl BuiltinHandle {
    pub fn stop(&self) {
        if let BuiltinHandle::Schedule { task } = self {
            task.abort();
        }
    }

    pub fn on_session_removed(&self, session_id: &str) {
        if let BuiltinHandle::SystemEvents { last, .. } = self {
            last.lock().unwrap().remove(session_id);
        }
    }

    pub fn on_session_updated(&self, instance_id: &str, params: &Value, emit: &EmitFn) {
        let BuiltinHandle::SystemEvents { config, last } = self else {
            return;
        };
        if !params["bot"].is_null() || !params["parentId"].is_null() {
            if let Some(sid) = params["id"].as_str() {
                last.lock().unwrap().remove(sid);
            }
            return;
        }
        let Some(sid) = params["id"].as_str() else { return };
        let status = params["status"].as_str().unwrap_or("").to_string();
        let pending = !params["pending"].is_null();
        // Always update `last` regardless of the title filter so renaming a session mid-run
        // neither misses real transitions nor fires stale transitions later.
        let prev = last.lock().unwrap().insert(sid.to_string(), (status.clone(), pending));
        let title = params["title"].as_str().unwrap_or("");
        if let Some(m) = config["match"].as_str().filter(|m| !m.is_empty()) {
            if !title.contains(m) {
                return;
            }
        }
        let Some((prev_status, prev_pending)) = prev else { return };
        let on: Vec<&str> = match config["on"].as_array() {
            Some(a) => a.iter().filter_map(|v| v.as_str()).collect(),
            None => vec!["error", "pending"],
        };
        let busy = |s: &str| s == "running" || s == "waiting-permission";
        let kind = if status == "error" && prev_status != "error" {
            "error"
        } else if pending && !prev_pending {
            "pending"
        } else if busy(&prev_status) && status == "idle" {
            "turnEnd"
        } else {
            return;
        };
        if !on.contains(&kind) {
            return;
        }
        let name = if title.is_empty() { sid } else { title };
        let what = match kind {
            "error" => "failed",
            "pending" => "is waiting for approval or an answer",
            _ => "finished a turn",
        };
        let at = params["updatedAt"]
            .as_i64()
            .unwrap_or_else(|| chrono::Local::now().timestamp_millis());
        emit(
            instance_id.to_string(),
            InboxEvent {
                event_id: format!("session/{sid}/{kind}/{at}"),
                source: Some("builtin://system-events".into()),
                event_type: format!("system.session.{kind}"),
                occurred_at: at,
                bot_id: None,
                thread: ThreadInfo {
                    id: format!("session:{sid}"),
                    channel_id: Some(sid.into()),
                    channel_type: "system".into(),
                    channel_name: Some(name.into()),
                    reply_to_id: None,
                    is_thread_scoped: true,
                },
                sender: Sender {
                    id: "system-events".into(),
                    name: Some("System".into()),
                    role: "system".into(),
                    meta: Value::Null,
                },
                routing: RoutingInfo {
                    addressed: true,
                    mentions: vec![],
                    priority: if kind == "error" { "high".into() } else { "normal".into() },
                },
                content: EventContent {
                    text: format!(
                        "Session \"{name}\" ({}) {what}.",
                        params["tool"].as_str().unwrap_or("")
                    ),
                    format: "plain".into(),
                    attachments: vec![],
                },
                url: None,
                meta: json!({"sessionId": sid, "kind": kind}),
            },
        );
    }
}

pub fn start_builtin(instance_id: String, connector_id: &str, config: Value, emit: EmitFn) -> Result<BuiltinHandle> {
    match connector_id {
        SCHEDULE | CRON_LEGACY => {
            let expr = config["schedule"].as_str().unwrap_or("").to_string();
            let parsed = cron::Cron::parse(&expr)?;
            let text = config["text"].as_str().unwrap_or("").to_string();
            let iid = instance_id.clone();
            let task = tokio::spawn(async move {
                const MAX_SLEEP: std::time::Duration = std::time::Duration::from_secs(30);
                // Track a monotonically advancing wall-clock cursor so early wake / NTP rollback
                // never double-fires a slot, while bounded <=30s sleeps detect system sleep wakeups
                // without silently skipping overdue runs.
                let mut cursor = chrono::Local::now();
                loop {
                    let Some(next) = parsed.next(cursor) else {
                        return;
                    };
                    loop {
                        let now = chrono::Local::now();
                        if now >= next {
                            break;
                        }
                        let wait = (next - now).to_std().unwrap_or_default().min(MAX_SLEEP);
                        tokio::time::sleep(wait).await;
                    }
                    let fired_at = chrono::Local::now();
                    cursor = cursor.max(next).max(fired_at);
                    let ts = next.timestamp_millis();
                    emit(
                        iid.clone(),
                        InboxEvent {
                            event_id: format!("cron:{ts}"),
                            source: Some(format!("builtin://schedule/{iid}")),
                            event_type: "system.schedule.fired".into(),
                            occurred_at: ts,
                            bot_id: None,
                            thread: ThreadInfo {
                                id: format!("schedule:{iid}:{ts}"),
                                channel_id: Some(iid.clone()),
                                channel_type: "system".into(),
                                channel_name: Some("Schedule".into()),
                                reply_to_id: None,
                                is_thread_scoped: true,
                            },
                            sender: Sender {
                                id: "schedule".into(),
                                name: Some("Schedule".into()),
                                role: "system".into(),
                                meta: Value::Null,
                            },
                            routing: RoutingInfo {
                                addressed: true,
                                mentions: vec![],
                                priority: "normal".into(),
                            },
                            content: EventContent {
                                text: text.clone(),
                                format: "plain".into(),
                                attachments: vec![],
                            },
                            url: None,
                            meta: json!({"scheduledAt": next.to_rfc3339()}),
                        },
                    );
                }
            });
            Ok(BuiltinHandle::Schedule { task })
        }
        SYSTEM_EVENTS | SESSION_EVENTS_LEGACY => Ok(BuiltinHandle::SystemEvents {
            config,
            last: Mutex::new(HashMap::new()),
        }),
        APP_CHANNEL => Ok(BuiltinHandle::AppChannel),
        other => Err(AppError::coded(
            error_codes::NOT_FOUND,
            "connector.notFound",
            format!("Unknown built-in connector: {other}"),
        )
        .param("id", other)
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_events_tracks_status_across_title_renames_and_clears_on_remove() {
        let events: Arc<Mutex<Vec<(String, InboxEvent)>>> = Arc::new(Mutex::new(vec![]));
        let events_cb = events.clone();
        let emit: EmitFn = Arc::new(move |iid, ev| {
            events_cb.lock().unwrap().push((iid, ev));
        });

        let handle = BuiltinHandle::SystemEvents {
            config: json!({ "match": "deploy", "on": ["turnEnd", "error"] }),
            last: Mutex::new(HashMap::new()),
        };

        // 1. Rename INTO filter mid-run must NOT miss the subsequent turnEnd transition.
        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s1", "title": "New chat", "status": "running", "tool": "claude" }),
            &emit,
        );
        assert!(events.lock().unwrap().is_empty());

        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s1", "title": "deploy prod", "status": "idle", "tool": "claude" }),
            &emit,
        );
        {
            let evs = events.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert_eq!(evs[0].1.event_type, "system.session.turnEnd");
            assert_eq!(evs[0].1.meta["sessionId"], "s1");
        }

        // 2. Rename OUT of filter while finishing, then back while idle must NOT falsely fire turnEnd.
        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s2", "title": "deploy api", "status": "running", "tool": "claude" }),
            &emit,
        );
        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s2", "title": "scratch", "status": "idle", "tool": "claude" }),
            &emit,
        );
        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s2", "title": "deploy api", "status": "idle", "tool": "claude" }),
            &emit,
        );
        assert_eq!(
            events.lock().unwrap().len(),
            1,
            "renaming an already-idle session back into filter must not fire stale turnEnd"
        );

        // 3. on_session_removed clears tracked state for the removed session.
        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s3", "title": "deploy db", "status": "running", "tool": "claude" }),
            &emit,
        );
        handle.on_session_removed("s3");
        if let BuiltinHandle::SystemEvents { ref last, .. } = handle {
            assert!(!last.lock().unwrap().contains_key("s3"));
        }
        handle.on_session_updated(
            "inst1",
            &json!({ "id": "s3", "title": "deploy db", "status": "idle", "tool": "claude" }),
            &emit,
        );
        assert_eq!(
            events.lock().unwrap().len(),
            1,
            "after removal, first observation of idle must not emit a transition"
        );
    }
}
