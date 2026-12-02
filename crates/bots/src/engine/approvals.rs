use super::helpers::{attr, blocking, now_ms, short_id, truncate};
use super::{Engine, Inbox, TurnTrust, APPROVAL_HOURS, OUTBOX_ATTEMPTS};
use crate::config::{BotConfig, Routine};
use crate::connectors::cron::Cron;
use crate::connectors::SendResult;
use crate::store::{ApprovalRow, ApprovalState, EventRow, OutboxRow, RoutineRun, TaskRow};
use anyhow::Result;
use serde_json::{json, Value};
use yi_proto::{error_codes, AppError};

impl Engine {
    // ---------- routines ----------

    /// Start the routines whose time has come. Times are worked out from now, so runs missed while the app was
    /// closed are skipped
    pub(super) fn schedule_routines(&self, c: &BotConfig) {
        let now = chrono::Local::now();
        let mut due = vec![];
        {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(c.id.clone()).or_default();
            rt.routine_due.retain(|id, _| c.routines.iter().any(|r| &r.id == id && r.enabled));
            for r in c.routines.iter().filter(|r| r.enabled) {
                let Ok(cron) = Cron::parse(&r.schedule) else { continue };
                let next = || cron.next(now).map(|t| t.timestamp_millis()).unwrap_or(i64::MAX);
                match rt.routine_due.get(&r.id) {
                    Some((schedule, at)) if *schedule == r.schedule => {
                        if now.timestamp_millis() >= *at {
                            due.push(r.clone());
                            rt.routine_due.insert(r.id.clone(), (r.schedule.clone(), next()));
                        }
                    }
                    _ => {
                        rt.routine_due.insert(r.id.clone(), (r.schedule.clone(), next()));
                    }
                }
            }
        }
        for r in due {
            let _ = self.start_routine(c, &r, false);
        }
    }

    /// One run: recorded, then handed to the Bot like any other message. A run while the previous one is still open
    /// is skipped (scheduled) or refused (manual)
    pub(super) fn start_routine(&self, c: &BotConfig, r: &Routine, manual: bool) -> Result<RoutineRun> {
        let now = now_ms();
        let mut run = RoutineRun {
            id: short_id("run"),
            bot_id: c.id.clone(),
            routine_id: r.id.clone(),
            name: r.name.clone(),
            state: "queued".into(),
            manual,
            started_at: now,
            ..Default::default()
        };
        let busy = self.store.runs(&c.id, Some(&r.id), 1)?.into_iter().any(|x| matches!(x.state.as_str(), "queued" | "running"));
        if busy {
            if manual {
                return Err(AppError::coded(
                    error_codes::BUSY,
                    "bots.routineStillRunning",
                    "The previous run of this routine is still in progress",
                )
                .into());
            }
            run.state = "skipped".into();
            run.summary = "The previous run had not finished".into();
            run.ended_at = Some(now);
            self.store.save_run(&run)?;
            self.changed();
            return Ok(run);
        }
        self.store.save_run(&run)?;
        let mut sop_attr = String::new();
        let mut body = r.prompt.trim().to_string();
        if let Some(sid) = r.sop_id.as_deref() {
            if let Some(sop) = c.find_sop(sid) {
                if sop.enabled {
                    sop_attr = format!(" sop=\"{}\"", attr(&sop.id));
                    body.push_str(&format!("\nFollow SOP `{}` (\"{}\") when spawning any task.", sop.id, sop.name));
                } else {
                    body.push_str(&format!("\n(Note: linked SOP `{}` \"{}\" is currently disabled.)", sop.id, sop.name));
                }
            }
        }
        let text = format!(
            "<routine run=\"{}\" name=\"{}\"{}{}>\n{}\n</routine>",
            run.id,
            attr(&r.name),
            sop_attr,
            if manual { " manual=\"true\"" } else { "" },
            body
        );
        self.push_item(&c.id, Inbox {
            text,
            events: vec![],
            wake: true,
            owner: false,
            trust: TurnTrust::External,
            workspaces: vec![],
            reviewing: vec![],
            run: Some(run.id.clone()),
            db_id: None,
        });
        self.changed();
        Ok(run)
    }

    // ---------- approvals ----------

    /// Code-enforced trust level of the Bot's current turn (defaults to Owner while idle / direct owner typing)
    pub(super) fn turn_trust(&self, bot_id: &str) -> TurnTrust {
        self.bots.lock().unwrap().get(bot_id).map(|r| r.turn_trust).unwrap_or(TurnTrust::Owner)
    }

    /// The engine (not the owner) started the Bot's current turn
    pub(super) fn engine_turn(&self, bot_id: &str) -> bool {
        self.turn_trust(bot_id) != TurnTrust::Owner
    }

    /// Keep an outgoing action for the owner; the Bot's tool call returns at once
    pub(super) fn draft(&self, c: &BotConfig, mut a: ApprovalRow) -> Result<Value> {
        a.id = short_id("ap");
        a.bot_id = c.id.clone();
        a.state = ApprovalState::Pending;
        a.created_at = now_ms();
        a.source = self
            .store
            .instances()
            .ok()
            .and_then(|l| l.into_iter().find(|i| i.id == a.instance_id))
            .map(|i| i.name)
            .unwrap_or_else(|| a.instance_id.clone());
        if let Some(e) = a.event_id.as_deref().and_then(|id| self.store.event(id).ok()) {
            a.quote_from = if e.sender_name.is_empty() { e.sender.clone() } else { e.sender_name.clone() };
            a.quote = truncate(e.text.trim(), 400);
        }
        self.store.save_approval(&a)?;
        let what = if a.kind == "reply" { "Reply waiting for your approval" } else { "Action waiting for your approval" };
        self.notify_owner(&c.id, &a.id, &format!("{what}: {}", truncate(&a.text, 200)));
        if let Ok(h) = self.hub() {
            h.emit_event(json!({"type": "bots.approval", "botId": c.id, "name": c.name, "id": a.id, "kind": a.kind, "text": truncate(&a.text, 200)}));
        }
        self.changed();
        Ok(json!(format!(
            "Drafted for the owner's approval (id {}); nothing was carried out yet. Don't retry or rephrase it: the \
             outcome arrives as a message. Undecided drafts are dropped after {APPROVAL_HOURS} hours.",
            a.id
        )))
    }

    /// The owner's decision on a draft: atomically claim it first so concurrent clicks cannot run twice, carry it out and tell the Bot
    pub(super) async fn decide(&self, id: &str, approve: bool, text: Option<String>) -> Result<Value> {
        let next = if approve { ApprovalState::Approved } else { ApprovalState::Rejected };
        let Some((mut ap, edited, original)) = self.store.claim_approval(id, next, now_ms(), text.as_deref())? else {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.approvalAlreadyHandled",
                "This approval has already been handled",
            )
            .into());
        };
        let what = if ap.kind == "reply" { "reply" } else { "action" };
        if !approve {
            self.push(&ap.bot_id, format!("<approval id=\"{}\" state=\"rejected\" kind=\"{}\" text=\"{}\">The owner rejected your drafted {what} ({}); it was not carried out.</approval>", ap.id, ap.kind, attr(&truncate(&ap.text, 120)), truncate(&ap.text, 200)), false);
            return Ok(json!(ap));
        }
        let result = if ap.kind == "reply" {
            let o = self
                .send_out(OutboxRow {
                    key: format!("reply:{}", ap.id),
                    instance_id: ap.instance_id.clone(),
                    kind: "reply".into(),
                    bot_id: Some(ap.bot_id.clone()),
                    thread: ap.thread.clone(),
                    reply_to: ap.reply_to.clone(),
                    text: ap.text.clone(),
                    ..Default::default()
                })
                .await;
            match o.state.as_str() {
                "sent" => "sent".to_string(),
                "gone" => "the conversation no longer accepts replies".to_string(),
                _ => format!("not sent yet ({}); it is retried automatically", o.error.unwrap_or_default()),
            }
        } else {
            match self.instance(&ap.instance_id) {
                None => "not run: the connector instance is not running".to_string(),
                Some(inst) => {
                    let (name, input) = (ap.tool.clone().unwrap_or_default(), ap.input.clone());
                    match blocking(move || inst.call_tool(&name, &input)).await {
                        Ok(Ok(v)) => truncate(&v, 1500),
                        Ok(Err(e)) | Err(e) => format!("failed: {e:#}"),
                    }
                }
            }
        };
        ap.result = Some(result.clone());
        self.store.save_approval(&ap)?;
        let notice = if edited {
            format!(
                "<approval id=\"{}\" state=\"approved\" kind=\"{}\" edited=\"true\" text=\"{}\">\n\
                 The owner edited your drafted {what} before approving it.\n\
                 Original: {}\n\
                 Sent: {}\n\
                 Result: {result}\n\
                 If the edit reflects a lasting style rule or preference, call memory_list then memory_save(scope: \"\", content: \"...\").\n\
                 </approval>",
                ap.id,
                ap.kind,
                attr(&truncate(&ap.text, 120)),
                truncate(&original, 400),
                truncate(&ap.text, 400),
            )
        } else {
            format!(
                "<approval id=\"{}\" state=\"approved\" kind=\"{}\" text=\"{}\">The owner approved your drafted {what} ({}). Result: {result}</approval>",
                ap.id,
                ap.kind,
                attr(&truncate(&ap.text, 120)),
                truncate(&ap.text, 200)
            )
        };
        self.push_trusted(&ap.bot_id, notice, true, TurnTrust::Review);
        Ok(json!(ap))
    }

    // ---------- outbox ----------

    /// Queue a message for a connector and try it right away; returns the row after that attempt. A key that is already
    /// queued or sent is not sent again
    pub(super) async fn send_out(&self, mut o: OutboxRow) -> OutboxRow {
        let now = now_ms();
        o.state = "pending".into();
        o.created_at = now;
        o.next_at = now;
        if !self.store.outbox_add(&o).unwrap_or(false) {
            return self.store.outbox_get(&o.key).unwrap_or(o);
        }
        self.attempt(o).await
    }

    pub(super) async fn attempt(&self, mut o: OutboxRow) -> OutboxRow {
        let r = match self.instance(&o.instance_id) {
            None => Err(AppError::coded(
                error_codes::DISCONNECTED,
                "connector.notRunning",
                "This connector instance is not running",
            )
            .into()),
            Some(inst) => {
                let m = o.clone();
                blocking(move || {
                    if m.kind == "notify" {
                        inst.notify(&m.text, &m.key)
                    } else {
                        inst.reply(&m.thread, m.reply_to.as_deref(), &m.key, &m.text)
                    }
                })
                .await
                .and_then(|r| r)
            }
        };
        o.attempts += 1;
        match r {
            Ok(SendResult::Sent) => {
                o.state = "sent".into();
                o.error = None;
            }
            Ok(SendResult::Gone) => o.state = "gone".into(),
            Err(e) => {
                o.error = Some(truncate(&format!("{e:#}"), 500));
                if o.attempts >= OUTBOX_ATTEMPTS {
                    o.state = "failed".into();
                } else {
                    o.next_at = now_ms() + (30_000i64 << (o.attempts - 1)).min(3_600_000);
                }
            }
        }
        let _ = self.store.outbox_save(&o);
        // A reply that never made it is worth a look; failed notifications are not (they are how people get told)
        if o.state == "failed" && o.kind == "reply" {
            if let Some(b) = &o.bot_id {
                self.attention(b, None, &format!("Reply failed to send ({}): {}", o.instance_id, truncate(&o.text, 200)), "low");
            }
        }
        self.changed();
        o
    }

    /// A task's acknowledgement as a reply in `e`'s conversation; None when its connector can't reply
    pub(super) fn ack_row(&self, t: &TaskRow, e: &EventRow, text: &str) -> Option<OutboxRow> {
        let can_reply = self.instance_plugin(&e.instance_id).and_then(|p| self.manifest(&p)).is_some_and(|m| m.has("reply"));
        let now = now_ms();
        can_reply.then(|| OutboxRow {
            key: format!("ack:{}", t.id),
            instance_id: e.instance_id.clone(),
            kind: "reply".into(),
            bot_id: Some(t.bot_id.clone()),
            thread: e.thread.clone(),
            reply_to: Some(e.key.clone()),
            text: truncate(text, 500),
            state: "pending".into(),
            created_at: now,
            next_at: now,
            ..Default::default()
        })
    }
}
