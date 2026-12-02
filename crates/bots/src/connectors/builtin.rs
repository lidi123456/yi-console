//! Built-in connectors (Rust, same interfaces as installable ones): `cron`, `session-events`, `app-notify`.

use super::cron::Cron;
use super::{Manifest, ConnectorHost, ConnectorInstance, ConnectorRuntime, SendResult, Sender, Text, TriggerEvent, API_VERSION};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use yi_proto::{error_codes, AppError};

pub const CRON: &str = "cron";
pub const SESSION_EVENTS: &str = "session-events";
pub const APP_NOTIFY: &str = "app-notify";
/// The single instance of `app-notify`, referenced in a Bot's `notify` list
pub const APP_INSTANCE: &str = "app";
/// Ids installable connectors may not take
pub const RESERVED: &[&str] = &[CRON, SESSION_EVENTS, APP_NOTIFY, "app", "builtin"];

fn text(label: &str) -> Text {
    Text { zh: label.into(), en: label.into() }
}

fn manifest(id: &str, name: Text, description: Text, caps: &[&str], config: Value, prompt: Option<&str>) -> Manifest {
    Manifest {
        id: id.into(),
        version: env!("CARGO_PKG_VERSION").into(),
        api: API_VERSION.into(),
        runtime: "builtin".into(),
        main: None,
        name,
        description,
        capabilities: caps.iter().map(|s| s.to_string()).collect(),
        permissions: Default::default(),
        config,
        prompt: prompt.map(str::to_string),
        singleton: false,
        bundled: false,
    }
}

/// Shows a system notification on the desktop (the frontend's notify preferences apply)
pub type AppNotify = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct Builtin {
    pub app_notify: AppNotify,
}

impl ConnectorRuntime for Builtin {
    fn kind(&self) -> &'static str {
        "builtin"
    }

    fn manifests(&self) -> Vec<Manifest> {
        let mut app = manifest(
            APP_NOTIFY,
            text("App notification"),
            text("System notifications on this computer"),
            &["notify"],
            json!({"type": "object", "properties": {}}),
            None,
        );
        app.singleton = true;
        vec![
            manifest(
                CRON,
                text("Schedule"),
                text("Fires on a cron schedule with a fixed instruction. Times missed while the app was not running are skipped"),
                &["trigger"],
                json!({
                    "type": "object",
                    "required": ["schedule", "text"],
                    "properties": {
                        "schedule": {"type": "string", "title": "cron", "description": "minute hour day month weekday, e.g. 0 9 * * 1-5", "x-ui": "cron", "x-en": {"title": "cron", "description": "minute hour day month weekday, e.g. 0 9 * * 1-5"}},
                        "text": {"type": "string", "title": "Instruction", "x-ui": "textarea", "x-en": {"title": "Instruction"}},
                    },
                }),
                Some("Scheduled events: the text is the owner's standing instruction for this time slot; treat it as an explicit request."),
            ),
            manifest(
                SESSION_EVENTS,
                text("Session events"),
                text("Fires when another session finishes a turn, fails or waits for approval (not the Bots' own sessions and tasks)"),
                &["trigger"],
                json!({
                    "type": "object",
                    "properties": {
                        "host": {"type": "string", "title": "Host", "description": "Empty means every connected host", "x-ui": "host", "x-en": {"title": "Host", "description": "Empty means every connected host"}},
                        "match": {"type": "string", "title": "Title contains", "description": "Only sessions whose title contains this text", "x-en": {"title": "Title contains", "description": "Only sessions whose title contains this text"}},
                        "on": {"type": "array", "title": "When", "items": {"enum": ["turnEnd", "error", "pending"]}, "default": ["error", "pending"], "x-ui": "checks", "x-en": {"title": "When"}, "x-labels": {"zh": ["Turn ends", "Error", "Waiting for approval"], "en": ["Turn ends", "Error", "Waiting for approval"]}},
                    },
                }),
                Some("Session events report what happened in other sessions. Look at the session only if the owner's sections ask for it; otherwise ignore."),
            ),
            app,
        ]
    }

    fn start(&self, connector_id: &str, host: Arc<dyn ConnectorHost>) -> Result<Arc<dyn ConnectorInstance>> {
        match connector_id {
            CRON => {
                let config = host.config();
                let cron = Cron::parse(config["schedule"].as_str().unwrap_or(""))?;
                let text = config["text"].as_str().unwrap_or("").to_string();
                let h = host.clone();
                let task = tokio::spawn(async move {
                    h.health("ok", "");
                    loop {
                        let Some(next) = cron.next(chrono::Local::now()) else {
                            h.health("error", "No next trigger time");
                            return;
                        };
                        let wait = (next - chrono::Local::now()).to_std().unwrap_or_default();
                        tokio::time::sleep(wait).await;
                        // Woke up much later (the computer slept): that time was missed, skip it
                        let late = chrono::Local::now() - next;
                        if late > chrono::Duration::minutes(2) {
                            continue;
                        }
                        let ts = next.timestamp_millis();
                        h.emit(TriggerEvent {
                            key: ts.to_string(),
                            thread: format!("cron:{}:{ts}", h.instance_id()),
                            sender: Sender { id: "cron".into(), name: Some("cron".into()), bot: false },
                            addressed: true,
                            text: text.clone(),
                            url: None,
                            at: ts,
                            meta: json!({"scheduledAt": next.to_rfc3339()}),
                        });
                    }
                });
                Ok(Arc::new(CronInstance { task }))
            }
            SESSION_EVENTS => {
                host.health("ok", "");
                Ok(Arc::new(SessionEvents { host, last: Mutex::new(HashMap::new()) }))
            }
            APP_NOTIFY => Ok(Arc::new(AppNotifyInstance { notify: self.app_notify.clone() })),
            _ => Err(AppError::coded(
                error_codes::NOT_FOUND,
                "connector.unknownBuiltin",
                format!("Unknown built-in connector: {connector_id}"),
            )
            .param("id", connector_id)
            .into()),
        }
    }
}

struct CronInstance {
    task: tokio::task::JoinHandle<()>,
}

impl ConnectorInstance for CronInstance {
    fn stop(&self) {
        self.task.abort();
    }
}

struct AppNotifyInstance {
    notify: AppNotify,
}

impl ConnectorInstance for AppNotifyInstance {
    fn stop(&self) {}
    fn notify(&self, text: &str, _key: &str) -> Result<SendResult> {
        let (title, body) = text.split_once('\n').unwrap_or(("Yi Console", text));
        (self.notify)(title, body);
        Ok(SendResult::Sent)
    }
}

struct SessionEvents {
    host: Arc<dyn ConnectorHost>,
    /// Last seen (status, has pending) per session, to report transitions only
    last: Mutex<HashMap<String, (String, bool)>>,
}

impl ConnectorInstance for SessionEvents {
    fn stop(&self) {}

    fn on_host_event(&self, host: &str, method: &str, params: &Value) {
        if method != "session.updated" {
            return;
        }
        // Never the Bots' own sessions: a Bot watching itself would loop
        if !params["bot"].is_null() || !params["parentId"].is_null() {
            return;
        }
        let config = self.host.config();
        if let Some(h) = config["host"].as_str().filter(|h| !h.is_empty()) {
            if h != host {
                return;
            }
        }
        let title = params["title"].as_str().unwrap_or("");
        if let Some(m) = config["match"].as_str().filter(|m| !m.is_empty()) {
            if !title.contains(m) {
                return;
            }
        }
        let on: Vec<&str> = match config["on"].as_array() {
            Some(a) => a.iter().filter_map(|v| v.as_str()).collect(),
            None => vec!["error", "pending"],
        };
        let Some(sid) = params["id"].as_str() else { return };
        let status = params["status"].as_str().unwrap_or("").to_string();
        let pending = !params["pending"].is_null();
        let key = format!("{host}/{sid}");
        let prev = self.last.lock().unwrap().insert(key, (status.clone(), pending));
        // The first sighting only records the state
        let Some((prev_status, prev_pending)) = prev else { return };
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
        let error_at = if kind == "error" {
            params["lastProcessErrorAt"].as_i64()
        } else {
            None
        };
        let at = error_at
            .or_else(|| params["updatedAt"].as_i64())
            .unwrap_or_else(|| chrono::Local::now().timestamp_millis());
        self.host.emit(TriggerEvent {
            key: format!("{host}/{sid}/{kind}/{at}"),
            thread: format!("session:{host}/{sid}"),
            sender: Sender { id: "session-events".into(), name: None, bot: false },
            addressed: false,
            text: format!("Session \"{name}\" ({}) on host {host} {what}.", params["tool"].as_str().unwrap_or("")),
            url: None,
            at,
            meta: json!({"host": host, "sessionId": sid, "kind": kind}),
        });
    }
}

/// The schema of a built-in plugin, for validation before an instance starts
pub fn schema(manifests: &[Manifest], connector_id: &str) -> Result<Value> {
    manifests
        .iter()
        .find(|m| m.id == connector_id)
        .map(|m| m.config.clone())
        .ok_or_else(|| {
            anyhow::Error::from(
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "connector.notFound",
                    format!("Connector not found: {connector_id}"),
                )
                .param("id", connector_id),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Host {
        config: Value,
        events: Mutex<Vec<TriggerEvent>>,
    }

    impl ConnectorHost for Host {
        fn instance_id(&self) -> &str {
            "i1"
        }
        fn config(&self) -> Value {
            self.config.clone()
        }
        fn emit(&self, event: TriggerEvent) {
            self.events.lock().unwrap().push(event);
        }
        fn kv_get(&self, _key: &str) -> Option<String> {
            None
        }
        fn kv_set(&self, _key: &str, _value: Option<&str>) {}
        fn log(&self, _level: &str, _message: &str) {}
        fn health(&self, _state: &str, _detail: &str) {}
    }

    #[test]
    fn session_events_report_transitions_of_other_sessions_only() {
        let host = Arc::new(Host { config: json!({"on": ["turnEnd", "pending"]}), ..Default::default() });
        let p = SessionEvents { host: host.clone(), last: Mutex::new(HashMap::new()) };
        let upd = |status: &str, pending: bool, bot: bool| {
            json!({"id": "s1", "title": "Build", "tool": "claude", "status": status, "updatedAt": 1,
                   "pending": if pending { json!({"title": "x"}) } else { Value::Null },
                   "bot": if bot { json!({"botId": "b"}) } else { Value::Null }})
        };
        p.on_host_event("local", "session.updated", &upd("running", false, false));
        p.on_host_event("local", "session.updated", &upd("waiting-permission", true, false));
        p.on_host_event("local", "session.updated", &upd("idle", false, false));
        p.on_host_event("local", "session.updated", &upd("error", false, false));
        p.on_host_event("local", "session.updated", &upd("running", false, true));
        let kinds: Vec<String> = host.events.lock().unwrap().iter().map(|e| e.meta["kind"].as_str().unwrap().to_string()).collect();
        // error is not in "on"; the Bot's own session is never reported
        assert_eq!(kinds, ["pending", "turnEnd"]);
    }

    #[test]
    fn session_error_events_use_the_process_exit_time() {
        let host = Arc::new(Host { config: json!({"on": ["error"]}), ..Default::default() });
        let p = SessionEvents { host: host.clone(), last: Mutex::new(HashMap::new()) };
        let mut update = json!({"id": "s1", "status": "running", "updatedAt": 1});
        p.on_host_event("local", "session.updated", &update);
        update["status"] = json!("error");
        update["lastProcessErrorAt"] = json!(2);
        p.on_host_event("local", "session.updated", &update);

        let events = host.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].at, 2);
        assert_eq!(events[0].key, "local/s1/error/2");
    }
}
