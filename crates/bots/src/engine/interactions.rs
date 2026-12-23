//! Unified human-in-the-loop Interactions (`reply`, `send`, `tool`, `spawn_task`, `task_decision`,
//! `task_ready`, `upgrade_worktree`, `config_change`, `claim_owner`, `confirm`) + scheduled routines.
//!
//! Interactions sync bidirectionally between Yi Console UI and external interactive connectors
//! (e.g. Feishu interactive cards), supporting `allow_once`, `allow_always` (auto-saving rules/policy),
//! `reject`, `option`, and `reply` / edited drafts.

use super::helpers::{attr, now_ms, short_id, truncate};
use super::{Engine, Inbox, TurnTrust, INTERACTION_DEFAULT_HOURS};
use crate::builtin::APP_INSTANCE;
use crate::builtin::cron::Cron;
use crate::config::{BotConfig, PolicyDecision, Routine};
use crate::store::{
    EventDisposition, ExternalCardRef, InteractionRow, InteractionState, OutboxRow, RoutineRun, TaskRow, TaskState,
};
use crate::ycp::protocol::{
    InteractionOption, InteractionPayload, InteractionResolveParams, OutboxPayload, OutboxTarget,
};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use yi_proto::{error_codes, AppError};

pub(super) const TASK_LIFECYCLE_INTERACTION_KINDS: &[&str] = &["task_ready", "task_decision"];

impl Engine {
    // ---------- Routines ----------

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
        let busy = self.store.has_active_routine_run(&c.id, &r.id)?;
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
        self.push_item(
            &c.id,
            Inbox {
                text,
                events: vec![],
                wake: true,
                owner: false,
                trust: TurnTrust::External,
                workspaces: vec![],
                reviewing: vec![],
                run: Some(run.id.clone()),
                rule_policy: None,
                allowed_task_modes: vec![],
                look_around: false,
                db_id: None,
            },
        );
        self.changed();
        Ok(run)
    }

    // ---------- Turn trust ----------

    pub(super) fn turn_trust(&self, bot_id: &str) -> TurnTrust {
        self.bots.lock().unwrap().get(bot_id).map(|r| r.turn_trust).unwrap_or(TurnTrust::Owner)
    }

    pub(super) fn engine_turn(&self, bot_id: &str) -> bool {
        self.turn_trust(bot_id) != TurnTrust::Owner
    }

    // ---------- Unified Interactions ----------

    /// Persist a new pending `InteractionRow`, emit a UI notification, and dispatch `confirm` cards
    /// to every external notify channel configured on `c.notify`.
    pub(super) async fn create_interaction(&self, c: &BotConfig, inter: InteractionRow) -> Result<InteractionRow> {
        let notify_external = inter.kind != "claim_owner";
        self.create_interaction_with_notify(c, inter, notify_external).await
    }

    pub(super) async fn create_interaction_with_notify(
        &self,
        c: &BotConfig,
        mut inter: InteractionRow,
        notify_external: bool,
    ) -> Result<InteractionRow> {
        let now = now_ms();
        if inter.id.is_empty() {
            inter.id = short_id("int");
        }
        inter.bot_id = c.id.clone();
        inter.state = InteractionState::Pending;
        inter.created_at = now;
        if inter.expires_at.is_none() && inter.kind != "task_ready" {
            inter.expires_at = Some(now + INTERACTION_DEFAULT_HOURS * 3_600_000);
        }
        if inter.options.is_empty() {
            let mut opts = vec![InteractionOption {
                id: "allow_once".into(),
                label: "Approve".into(),
                style: "primary".into(),
            }];
            if inter.allow_always {
                opts.push(InteractionOption {
                    id: "allow_always".into(),
                    label: "Always allow".into(),
                    style: "default".into(),
                });
            }
            opts.push(InteractionOption {
                id: "reject".into(),
                label: "Reject".into(),
                style: "danger".into(),
            });
            inter.options = opts;
        }

        // Pre-allocate outbox IDs for external notify channels so ack can link externalMessageId back.
        // Security: `claim_owner` is strictly verified in Yi Console App and NEVER sent to external channels.
        let send_external = notify_external && inter.kind != "claim_owner";
        let mut to_send: Vec<OutboxRow> = vec![];
        if send_external {
            for target in &c.notify {
                if target == APP_INSTANCE {
                    // In-App interactive alerts are delivered exclusively via `bots.interaction`;
                    // never enqueue a duplicate built-in `"app"` outbox `bots.notify` row.
                    continue;
                }
                let ob_id = short_id("ob");
                let binding_id = self.store.binding(target, &c.id).ok().flatten().map(|b| b.id);
                inter.external_refs.push(ExternalCardRef {
                    connector_id: target.clone(),
                    outbox_id: ob_id.clone(),
                    channel_id: None,
                    thread_id: None,
                    external_message_id: None,
                });
                let payload_inter = InteractionPayload {
                    interaction_id: inter.id.clone(),
                    kind: inter.kind.clone(),
                    title: inter.title.clone(),
                    summary: inter.summary.clone(),
                    details: inter.details.clone(),
                    allow_edit: inter.allow_edit,
                    allow_always: inter.allow_always,
                    expires_at: inter.expires_at,
                    options: inter.options.clone(),
                };
                to_send.push(OutboxRow {
                    id: ob_id,
                    idempotency_key: format!("confirm:{}:{target}", inter.id),
                    connector_id: target.clone(),
                    bot_id: Some(c.id.clone()),
                    binding_id,
                    action: "confirm".into(),
                    target: OutboxTarget::default(),
                    payload: OutboxPayload {
                        text: format!("{}: {}", inter.title, inter.summary),
                        format: "markdown".into(),
                        interaction: Some(payload_inter),
                        attachments: vec![],
                        meta: json!({ "interactionId": inter.id }),
                    },
                    ..Default::default()
                });
            }
        }

        // Record the task session that receives the pending card (verified to belong to this Bot)
        // so later upgrades (e.g. `upgrade_worktree`) still settle the card on the original session.
        if let Some(obj) = inter.payload.as_object_mut() {
            obj.remove("_cardTaskSessionId");
        }
        if let Some(tsid) = inter
            .task_id
            .as_deref()
            .and_then(|tid| self.store.task(tid).ok())
            .filter(|t| t.bot_id == inter.bot_id)
            .and_then(|t| t.session_id)
        {
            if inter.payload.is_null() {
                inter.payload = json!({});
            }
            if let Some(obj) = inter.payload.as_object_mut() {
                obj.insert("_cardTaskSessionId".into(), json!(tsid));
            }
        }

        self.store.save_interaction(&inter)?;
        self.emit_interaction_card(&inter);
        if notify_external || inter.kind == "claim_owner" {
            let session_id = self
                .store
                .bot(&c.id)
                .ok()
                .and_then(|b| b.session.map(|s| s.session_id));
            self.backend.emit_bot_event(json!({
                "type": "bots.interaction",
                "botId": c.id,
                "botName": c.name,
                "id": inter.id,
                "kind": inter.kind,
                "taskId": inter.task_id,
                "sessionId": session_id,
                "title": inter.title,
                "summary": truncate(&inter.summary, 240),
            }));
        }
        self.changed();

        for row in to_send {
            self.enqueue_outbox(row).await;
        }
        Ok(inter)
    }

    /// Create an inline `task_ready` acceptance card on the Bot (and linked Task) chat timeline
    /// when a task finishes and is ready for owner review. Never auto-expires.
    pub(super) async fn create_task_ready_interaction(
        &self,
        c: &BotConfig,
        t: &TaskRow,
        summary: &str,
        details: Option<&str>,
        notify_external: bool,
    ) -> Result<InteractionRow> {
        self.settle_task_interactions(
            &t.id,
            TASK_LIFECYCLE_INTERACTION_KINDS,
            "superseded",
            "system",
            "Superseded by newer report",
            Some("Superseded by newer report"),
        )
        .await;
        let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
        let branch = t
            .worktree
            .as_ref()
            .and_then(|w| w["branch"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let trimmed = summary.trim();
        let summary_text = if trimmed.is_empty() {
            "Ready for your review".to_string()
        } else {
            truncate(trimmed, 500)
        };
        self.create_interaction_with_notify(
            c,
            InteractionRow {
                kind: "task_ready".into(),
                task_id: Some(t.id.clone()),
                title: t.title.clone(),
                summary: summary_text,
                details: details.map(|d| truncate(d, 1500)),
                options: vec![InteractionOption {
                    id: "allow_once".into(),
                    label: "Mark done".into(),
                    style: "primary".into(),
                }],
                allow_edit: false,
                allow_always: false,
                expires_at: None,
                payload: json!({
                    "taskId": t.id,
                    "branch": branch,
                    "hasWorktree": t.worktree.is_some(),
                    "mode": t.mode(),
                }),
                ..Default::default()
            },
            notify_external,
        )
        .await
    }

    /// Settle any pending interactions matching `kinds` for `task_id` in place (updating both
    /// external interactive cards and inline chat timeline cards). Returns the number of rows
    /// settled or expired.
    pub(super) async fn settle_task_interactions(
        &self,
        task_id: &str,
        kinds: &[&str],
        decision: &str,
        resolved_by: &str,
        status_line: &str,
        result: Option<&str>,
    ) -> usize {
        if kinds.is_empty() {
            return 0;
        }
        let Ok(pending) = self.store.pending_interactions_for_task(task_id, None) else {
            return 0;
        };
        let now = now_ms();
        let mut settled = 0usize;
        for inter in pending {
            if !kinds.iter().any(|k| *k == inter.kind.as_str()) {
                continue;
            }
            if let Ok(Some(mut claimed)) = self.store.claim_interaction(
                &inter.id,
                InteractionState::Resolved,
                decision,
                None,
                None,
                None,
                resolved_by,
                now,
            ) {
                if let Some(res) = result {
                    claimed.result = Some(res.to_string());
                    let _ = self.store.update_interaction_result(&claimed.id, claimed.result.as_deref());
                }
                let latest = self.store.interaction(&claimed.id).unwrap_or(claimed);
                if decision == "superseded" && !latest.referenced_event_ids().is_empty() {
                    let note = result.unwrap_or(status_line);
                    self.close_interaction_events_if_unblocked(
                        &latest,
                        EventDisposition::Ignored,
                        Some(note),
                    );
                }
                self.sync_interaction_cards(&latest, status_line).await;
                self.emit_interaction_card(&latest);
                settled += 1;
            } else if let Ok(Some(expired)) = self.store.expire_interaction(&inter.id, now) {
                // Fallback for overdue pending rows whose `expires_at <= now` before the next 30s tick.
                self.close_interaction_events_if_unblocked(
                    &expired,
                    EventDisposition::Ignored,
                    Some("confirmation expired"),
                );
                self.sync_interaction_cards(&expired, "Expired (no response in time)")
                    .await;
                self.emit_interaction_card(&expired);
                settled += 1;
            }
        }
        settled
    }

    /// Convenience wrapper for settling only pending `task_ready` interactions for `task_id`.
    #[allow(dead_code)]
    pub(super) async fn settle_task_ready_interactions(
        &self,
        task_id: &str,
        decision: &str,
        resolved_by: &str,
        status_line: &str,
        result: Option<&str>,
    ) {
        self.settle_task_interactions(
            task_id,
            &["task_ready"],
            decision,
            resolved_by,
            status_line,
            result,
        )
        .await;
    }

    /// Create a Yi-Console-only `claim_owner` card when an external DM arrives for a connector
    /// that has no owner identities configured yet (deduplicated per bot/connector/sender).
    pub(super) async fn maybe_create_owner_claim(
        &self,
        c: &BotConfig,
        connector_id: &str,
        ev: &crate::ycp::protocol::InboxEvent,
    ) -> Result<()> {
        let sender_id = ev.sender.id.trim();
        if sender_id.is_empty() {
            return Ok(());
        }
        let pending = self
            .store
            .interactions(Some(&c.id), Some(InteractionState::Pending), 50)
            .unwrap_or_default();
        let dup = pending.iter().any(|it| {
            it.kind == "claim_owner"
                && it.payload["connectorId"].as_str() == Some(connector_id)
                && it.payload["senderId"].as_str() == Some(sender_id)
        });
        if dup {
            return Ok(());
        }
        let sender_name = ev
            .sender
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(sender_id);
        let conn_label = self.connector_label(connector_id);
        let sample = truncate(ev.content.text.trim(), 120);
        let _ = self
            .create_interaction(
                c,
                InteractionRow {
                    kind: "claim_owner".into(),
                    title: format!("Confirm owner on {conn_label}: {sender_name}"),
                    summary: if sample.is_empty() {
                        format!("{sender_name} sent a direct message via {conn_label}.")
                    } else {
                        format!("{sender_name} sent: \"{sample}\"")
                    },
                    payload: json!({
                        "connectorId": connector_id,
                        "connectorName": conn_label,
                        "senderId": sender_id,
                        "senderName": sender_name,
                        "channelId": ev.thread.channel_id.clone().unwrap_or_default(),
                        "threadId": ev.thread.id,
                        "sampleText": sample,
                    }),
                    options: vec![
                        InteractionOption {
                            id: "allow_once".into(),
                            label: "Yes, that's me".into(),
                            style: "primary".into(),
                        },
                        InteractionOption {
                            id: "reject".into(),
                            label: "Not me".into(),
                            style: "default".into(),
                        },
                    ],
                    allow_edit: false,
                    allow_always: false,
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    /// External connector callback (`interactions/resolve`): verifies binding scope & configured Owner identity,
    /// rejects `claim_owner` (App-only), then delegates to `resolve_interaction`.
    pub async fn ycp_resolve_interaction(&self, connector_id: &str, p: InteractionResolveParams) -> Result<Value> {
        let Some(binding) = self.store.binding(connector_id, &p.bot_id)? else {
            return Ok(json!({ "status": "forbidden", "interaction": null }));
        };
        if !binding.enabled || !binding.scopes.iter().any(|s| s == "interactions:resolve") {
            return Ok(json!({ "status": "forbidden", "interaction": null }));
        }
        let bot = self.store.bot(&p.bot_id)?;
        // Security: external resolution ALWAYS requires an explicit owner identity configured on BotConfig.owners.
        if !bot.config.is_owner_sender(connector_id, &p.actor.id) {
            return Ok(json!({ "status": "forbidden", "interaction": null }));
        }

        let existing = match self.store.interaction(&p.interaction_id) {
            Ok(i) => i,
            Err(_) => return Ok(json!({ "status": "already_handled", "interaction": null })),
        };
        if existing.bot_id != p.bot_id || existing.kind == "claim_owner" {
            return Ok(json!({ "status": "forbidden", "interaction": null }));
        }
        let now = now_ms();
        if existing.state == InteractionState::Expired
            || (existing.state == InteractionState::Pending && existing.expires_at.is_some_and(|exp| now >= exp))
        {
            return Ok(json!({ "status": "expired", "interaction": existing }));
        }
        if existing.state != InteractionState::Pending {
            return Ok(json!({ "status": "already_handled", "interaction": existing }));
        }
        if !matches!(
            p.decision.as_str(),
            "allow_once" | "allow_always" | "reject" | "option" | "reply"
        ) {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.invalidInteractionDecision",
                format!(
                    "Invalid interaction decision `{}`; expected allow_once, allow_always, reject, option, or reply",
                    p.decision
                ),
            )
            .param("decision", p.decision.as_str())
            .into());
        }
        if existing.kind == "task_ready" && p.decision == "reject" {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.taskReviewCannotReject",
                "Task review (`task_ready`) cannot be rejected; use `allow_once` to mark done",
            )
            .into());
        }

        let actor_label = p
            .actor
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|n| format!("{n} ({connector_id})"))
            .unwrap_or_else(|| format!("{} ({connector_id})", p.actor.id));
        match self
            .resolve_interaction(
                &p.interaction_id,
                &p.decision,
                p.option_id.as_deref(),
                p.edited_text.as_deref(),
                p.comment.as_deref(),
                &actor_label,
            )
            .await
        {
            Ok(inter) => Ok(json!({ "status": "resolved", "interaction": inter })),
            Err(_) => {
                let latest = self.store.interaction(&p.interaction_id).ok();
                let status = if latest.as_ref().is_some_and(|i| {
                    i.state == InteractionState::Expired
                        || (i.state == InteractionState::Pending && i.expires_at.is_some_and(|exp| now_ms() >= exp))
                }) {
                    "expired"
                } else {
                    "already_handled"
                };
                Ok(json!({ "status": status, "interaction": latest }))
            }
        }
    }

    /// Resolve a pending Interaction from either Yi Console UI or an external connector.
    pub async fn resolve_interaction(
        &self,
        id: &str,
        decision: &str,
        option_id: Option<&str>,
        edited_text: Option<&str>,
        comment: Option<&str>,
        resolved_by: &str,
    ) -> Result<InteractionRow> {
        if !matches!(decision, "allow_once" | "allow_always" | "reject" | "option" | "reply") {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.invalidInteractionDecision",
                format!(
                    "Invalid interaction decision `{decision}`; expected allow_once, allow_always, reject, option, or reply"
                ),
            )
            .param("decision", decision)
            .into());
        }
        let existing = self.store.interaction(id)?;
        if existing.kind == "task_ready" && decision == "reject" {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.taskReviewCannotReject",
                "Task review (`task_ready`) cannot be rejected; use `allow_once` to mark done or reply in Bot chat with feedback",
            )
            .into());
        }
        let effective_edited = if existing.allow_edit { edited_text } else { None };
        let next_state = if decision == "reject" {
            InteractionState::Rejected
        } else {
            InteractionState::Resolved
        };
        let Some(mut inter) = self.store.claim_interaction(
            id,
            next_state,
            decision,
            option_id,
            effective_edited,
            comment,
            resolved_by,
            now_ms(),
        )? else {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.interactionAlreadyHandled",
                "This confirmation has already been handled or expired",
            )
            .into());
        };

        // Always-allow: automatically promote the matching policy slot so future similar actions run autonomously!
        let mut learned_policy_note = String::new();
        if decision == "allow_always" && inter.allow_always {
            if let Some(slot) = inter.payload["policySlot"].as_str() {
                if let Ok(_) = self.apply_always_allow_slot(&inter.bot_id, slot).await {
                    learned_policy_note = format!(" (Saved always-allow rule for `{slot}`.)");
                }
            }
        }

        if next_state == InteractionState::Rejected {
            let reason = comment.unwrap_or("Rejected by owner");
            inter.result = Some(format!("rejected: {reason}"));
            let _ = self.store.update_interaction_result(&inter.id, inter.result.as_deref());
            // Re-read so concurrent outbox/ack updates to external_refs are preserved.
            let inter_id = inter.id.clone();
            let inter = self.store.interaction(&inter_id).unwrap_or(inter);
            self.sync_interaction_cards(&inter, &format!("Rejected by {resolved_by}")).await;
            self.emit_interaction_card(&inter);
            let reject_msg = format!(
                "<interaction id=\"{}\" kind=\"{}\" state=\"rejected\" title=\"{}\">Owner ({resolved_by}) rejected: {reason}</interaction>",
                inter.id,
                inter.kind,
                attr(&truncate(&inter.title, 120)),
            );
            if inter.kind == "tool" {
                if let Some(tid) = inter.task_id.as_deref() {
                    if let Ok(mut t) = self.store.task(tid) {
                        if t.bot_id == inter.bot_id && !t.manual && t.state.is_active() && t.session_id.is_some() {
                            let _ = self.send_to_task(&mut t, reject_msg.clone()).await;
                        }
                    }
                }
            }
            let wake = inter.kind == "confirm" || inter.kind == "config_change";
            let ev_ids = inter.referenced_event_ids();
            if !wake {
                let note = comment
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|c| format!("confirmation rejected: {}", truncate(c, 120)))
                    .unwrap_or_else(|| "confirmation rejected".into());
                self.close_interaction_events_if_unblocked(&inter, EventDisposition::Ignored, Some(&note));
            }
            self.push_with_events(
                &inter.bot_id,
                reject_msg,
                wake,
                TurnTrust::External,
                if wake { ev_ids } else { vec![] },
            );
            self.changed();
            return Ok(inter);
        }

        // Snapshot the task session before execution so legacy rows (without `_cardTaskSessionId`)
        // still settle their original session if `execute_resolved_interaction` upgrades it in place.
        let pre_exec_task_sid = inter
            .task_id
            .as_deref()
            .and_then(|tid| self.store.task(tid).ok())
            .filter(|t| t.bot_id == inter.bot_id)
            .and_then(|t| t.session_id);

        // Carry out the confirmed action (boxed so deep async chains stay within Windows thread stack limits)
        let outcome = Box::pin(self.execute_resolved_interaction(
            &inter,
            decision,
            option_id,
            effective_edited,
            comment,
            resolved_by,
        ))
        .await;
        let result_str = match outcome {
            Ok(s) => format!("{s}{learned_policy_note}"),
            Err(e) => format!("failed: {e:#}"),
        };
        inter.result = Some(result_str.clone());
        let _ = self.store.update_interaction_result(&inter.id, inter.result.as_deref());
        // Re-read so concurrent outbox/ack updates to external_refs are preserved.
        let inter_id = inter.id.clone();
        let inter = self.store.interaction(&inter_id).unwrap_or(inter);

        let badge_text = match (inter.kind.as_str(), decision, option_id) {
            ("task_ready", _, _) => format!("Marked done by {resolved_by}"),
            (_, "option", Some(o)) => format!("Confirmed ({o}) by {resolved_by}"),
            (_, "allow_always", _) => format!("Always allowed by {resolved_by}"),
            _ => format!("Approved by {resolved_by}"),
        };
        self.sync_interaction_cards(&inter, &badge_text).await;
        self.emit_interaction_card_with_fallback(&inter, pre_exec_task_sid.as_deref());

        // Wake the Bot with Review trust (except task_ready mark-done, and task_decision on worktree/scratch
        // which resumed the task directly)
        let wake = inter.kind != "task_ready"
            && !(inter.kind == "task_decision" && inter.payload["mode"].as_str() != Some("repo"));
        let edited_info = effective_edited
            .filter(|t| !t.trim().is_empty())
            .map(|t| format!("\nEdited text: {}", truncate(t, 400)))
            .unwrap_or_default();
        let comment_info = comment
            .filter(|c| !c.trim().is_empty())
            .map(|c| format!("\nOwner note: {}", truncate(c, 300)))
            .unwrap_or_default();
        let resolved_msg = format!(
            "<interaction id=\"{}\" kind=\"{}\" state=\"resolved\" decision=\"{}\" title=\"{}\">\n\
             Owner ({resolved_by}) resolved \"{}\".{edited_info}{comment_info}\n\
             Result: {result_str}\n\
             </interaction>",
            inter.id,
            inter.kind,
            attr(decision),
            attr(&truncate(&inter.title, 120)),
            inter.title,
        );
        // Forward Task-initiated MCP tool results back to the active Task session as well.
        if inter.kind == "tool" {
            if let Some(tid) = inter.task_id.as_deref() {
                if let Ok(mut t) = self.store.task(tid) {
                    if t.bot_id == inter.bot_id && !t.manual && t.state.is_active() && t.session_id.is_some() {
                        let _ = self.send_to_task(&mut t, resolved_msg.clone()).await;
                    }
                }
            }
        }
        let ev_ids = if wake { inter.referenced_event_ids() } else { vec![] };
        self.push_with_events(&inter.bot_id, resolved_msg, wake, TurnTrust::Review, ev_ids);
        self.changed();
        Ok(inter)
    }

    async fn apply_always_allow_slot(&self, bot_id: &str, slot: &str) -> Result<()> {
        self.save_mut_with(bot_id, "bot", false, |c| {
            match slot {
                "replyOwner" => c.policy.reply_owner = PolicyDecision::Auto,
                "replyExternal" => c.policy.reply_external = PolicyDecision::Auto,
                "sendExternal" => c.policy.send_external = PolicyDecision::Auto,
                "spawnReadonlyTask" => c.policy.spawn_readonly_task = PolicyDecision::Auto,
                "spawnMutateTask" => c.policy.spawn_mutate_task = PolicyDecision::Auto,
                "toolRead" => c.policy.tool_read = PolicyDecision::Auto,
                "toolWrite" => c.policy.tool_write = PolicyDecision::Auto,
                "toolDestructive" => c.policy.tool_destructive = PolicyDecision::Auto,
                other => {
                    if let Some(tool_key) = other.strip_prefix("tool:") {
                        if !tool_key.is_empty() {
                            c.policy.tool_overrides.insert(tool_key.to_string(), PolicyDecision::Auto);
                        }
                    }
                }
            }
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn execute_resolved_interaction(
        &self,
        inter: &InteractionRow,
        decision: &str,
        option_id: Option<&str>,
        edited_text: Option<&str>,
        comment: Option<&str>,
        resolved_by: &str,
    ) -> Result<String> {
        let p = &inter.payload;
        match inter.kind.as_str() {
            "reply" | "send" => {
                let cid = p["connectorId"].as_str().ok_or_else(|| anyhow!("Missing connectorId"))?;
                let text = edited_text
                    .filter(|_| inter.allow_edit)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| p["text"].as_str())
                    .unwrap_or("")
                    .to_string();
                let mut verified_attachments = vec![];
                if let Some(raw_atts) = p.get("attachments").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
                    let snaps: Vec<super::media_guard::ValidatedAttachment> =
                        serde_json::from_value(raw_atts.clone())
                            .map_err(|e| anyhow!("Corrupt attachment snapshot in interaction payload: {e}"))?;
                    let bot = self.store.bot(&inter.bot_id)?;
                    let (roots, subroots) = self.allowed_media_roots_for_bot(&bot.config, cid, false);
                    verified_attachments = super::media_guard::reverify_attachments_for_replay(
                        &snaps,
                        &self.backend.data_dir(),
                        &roots,
                        &subroots,
                    )?;
                }
                let binding_id = self.store.binding(cid, &inter.bot_id).ok().flatten().map(|b| b.id);
                let row = self
                    .enqueue_outbox(OutboxRow {
                        id: short_id("ob"),
                        idempotency_key: format!("inter:{}:{}", inter.kind, inter.id),
                        connector_id: cid.into(),
                        bot_id: Some(inter.bot_id.clone()),
                        binding_id,
                        action: inter.kind.clone(),
                        target: OutboxTarget {
                            thread_id: p["threadId"].as_str().map(str::to_string),
                            channel_id: p["channelId"].as_str().map(str::to_string),
                            reply_to_id: p["replyToId"].as_str().map(str::to_string),
                            external_message_id: None,
                        },
                        payload: OutboxPayload {
                            text,
                            format: p["format"].as_str().unwrap_or("plain").into(),
                            interaction: None,
                            attachments: verified_attachments,
                            meta: json!({}),
                        },
                        ..Default::default()
                    })
                    .await;
                if let Some(eid) = inter.event_id.as_deref() {
                    let note = if inter.kind == "reply" { "replied" } else { "sent" };
                    let _ = self.store.transition_event_disposition(
                        &inter.bot_id,
                        eid,
                        EventDisposition::Queued,
                        EventDisposition::Delivered,
                        Some(note),
                    );
                }
                Ok(format!("outbox queued ({}, state={})", row.id, row.state))
            }
            "tool" => {
                let cid = p["connectorId"].as_str().ok_or_else(|| anyhow!("Missing connectorId"))?;
                let server_name = p["server"].as_str().unwrap_or("");
                let tool_name = p["tool"]
                    .as_str()
                    .or_else(|| p["name"].as_str())
                    .ok_or_else(|| anyhow!("Missing MCP tool name"))?;
                let arguments = p
                    .get("arguments")
                    .or_else(|| p.get("input"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if let Some(raw_vf) = p.get("verifiedFiles").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
                    let snaps: Vec<super::media_guard::VerifiedLocalFile> =
                        serde_json::from_value(raw_vf.clone())
                            .map_err(|e| anyhow!("Corrupt verifiedFiles snapshot in interaction payload: {e}"))?;
                    let bot = self.store.bot(&inter.bot_id)?;
                    let (roots, subroots) = self.allowed_media_roots_for_bot(&bot.config, cid, false);
                    super::media_guard::reverify_mcp_files_for_replay(
                        &snaps,
                        &arguments,
                        &self.backend.data_dir(),
                        &roots,
                        &subroots,
                    )?;
                }
                let live = self
                    .ycp
                    .live_of(cid)
                    .ok_or_else(|| anyhow!("Connector `{cid}` is currently offline"))?;
                let servers = live.mcp_servers_snapshot();
                let srv = if !server_name.is_empty() {
                    servers.into_iter().find(|s| s.name == server_name)
                } else {
                    servers.into_iter().next()
                }
                .ok_or_else(|| anyhow!("MCP server `{server_name}` is no longer exposed by connector `{cid}`"))?;
                let allow_stdio = self.connector_allow_stdio_mcp(cid);
                let res = crate::ycp::mcp_client::call_tool(&srv, allow_stdio, tool_name, arguments).await?;
                Ok(truncate(&serde_json::to_string(&res).unwrap_or_default(), 1500))
            }
            "spawn_task" => {
                let bot = self.store.bot(&inter.bot_id)?;
                let mut args = p["args"].clone();
                if let Some(note) = comment.filter(|s| !s.trim().is_empty()) {
                    let prev = args["note"].as_str().unwrap_or("");
                    args["note"] = json!(format!("{prev} (Owner note: {note})").trim());
                }
                let spawned = self.execute_spawn_task(&bot.config, args, false).await?;
                Ok(serde_json::to_string(&spawned).unwrap_or_else(|_| "spawned".into()))
            }
            "upgrade_worktree" => {
                let tid = inter
                    .task_id
                    .as_deref()
                    .or_else(|| p["taskId"].as_str())
                    .ok_or_else(|| anyhow!("Missing taskId"))?;
                let text = p["text"].as_str().unwrap_or("Continue in worktree mode.");
                let bot = self.store.bot(&inter.bot_id)?;
                let mut t = self.store.task(tid)?;
                if t.bot_id != inter.bot_id {
                    return Err(anyhow!("Task not found: {tid}"));
                }
                let upgraded = self.upgrade_task_to_worktree(&bot.config, &mut t, text).await?;
                Ok(serde_json::to_string(&upgraded).unwrap_or_else(|_| "upgraded".into()))
            }
            "task_decision" => {
                let tid = inter
                    .task_id
                    .as_deref()
                    .or_else(|| p["taskId"].as_str())
                    .ok_or_else(|| anyhow!("Missing taskId"))?;
                let answer = option_id
                    .and_then(|oid| inter.options.iter().find(|o| o.id == oid).map(|o| o.label.clone()))
                    .or_else(|| edited_text.filter(|_| inter.allow_edit).map(str::to_string))
                    .or_else(|| comment.map(str::to_string))
                    .unwrap_or_else(|| decision.to_string());
                let full_answer = match comment.filter(|c| !c.trim().is_empty()) {
                    Some(c) if !answer.contains(c) => format!("{answer} ({c})"),
                    _ => answer,
                };
                // The primary `task_decision` card was already claimed as `Resolved` by `resolve_interaction`,
                // so passing `settle_decisions = true` safely supersedes only any stale/duplicate pending rows.
                self.apply_task_answer(tid, &full_answer, true).await?;
                Ok(format!("answered task {tid}: {full_answer}"))
            }
            "task_ready" => {
                let tid = inter
                    .task_id
                    .as_deref()
                    .or_else(|| p["taskId"].as_str())
                    .ok_or_else(|| anyhow!("Missing taskId"))?;
                let note = format!("Marked done by {resolved_by}");
                Box::pin(self.mark_task_done_inner(tid, Some(&inter.bot_id), &note, true, resolved_by))
                    .await?;
                Ok(format!("marked task {tid} done"))
            }
            "config_change" => {
                if let Some(patch) = p.get("changes").filter(|v| v.is_object()).cloned() {
                    let normalized = super::helpers::normalize_config_patch_aliases(&patch)?;
                    self.save_mut_with(&inter.bot_id, "bot", true, |latest| {
                        let mut merged = serde_json::to_value(&*latest)?;
                        super::helpers::merge_patch(&mut merged, &normalized);
                        let mut next: BotConfig = serde_json::from_value(merged)
                            .map_err(|e| anyhow!("Merged configuration is invalid: {e}"))?;
                        next.id = latest.id.clone();
                        *latest = next;
                        Ok(())
                    })
                    .await?;
                } else {
                    let next = super::helpers::parse_bot_config(&p["config"])?;
                    self.save_with(next, "bot", true).await?;
                }
                Ok("configuration updated".into())
            }
            "claim_owner" => {
                let cid = p["connectorId"].as_str().ok_or_else(|| anyhow!("Missing connectorId"))?;
                let sender_id = p["senderId"].as_str().ok_or_else(|| anyhow!("Missing senderId"))?;
                let sender_name = p["senderName"].as_str().unwrap_or(sender_id);
                let channel_id = p["channelId"].as_str().unwrap_or("");
                self.save_mut_with(&inter.bot_id, "user", false, |c| {
                    if let Some(entry) = c.owners.iter_mut().find(|o| o.connector_id == cid) {
                        if !entry.ids.iter().any(|x| x == sender_id) {
                            entry.ids.push(sender_id.to_string());
                        }
                    } else {
                        c.owners.push(crate::config::OwnerIdentity {
                            connector_id: cid.to_string(),
                            ids: vec![sender_id.to_string()],
                        });
                    }
                    if !c.notify.iter().any(|n| n == cid) {
                        c.notify.push(cid.to_string());
                    }
                    Ok(())
                })
                .await?;
                if let Ok(mut conn) = self.store.external_connector(cid) {
                    let manifests = crate::ycp::discover_local_manifests(&self.backend.data_dir(), None);
                    let schema_props = if !conn.manifest_dir.is_empty() {
                        manifests
                            .iter()
                            .find(|m| m.dir.eq_ignore_ascii_case(&conn.manifest_dir))
                            .and_then(|m| m.config_schema.get("properties"))
                            .and_then(Value::as_object)
                    } else {
                        None
                    };
                    if let Some(obj) = conn.config.as_object_mut() {
                        let mut touched = false;
                        let has_owner_user_key = schema_props.is_some_and(|p| p.contains_key("ownerUserId"))
                            || obj.contains_key("ownerUserId");
                        let has_owner_open_key = schema_props.is_some_and(|p| p.contains_key("ownerOpenId"))
                            || obj.contains_key("ownerOpenId")
                            || sender_id.starts_with("ou_");
                        let has_default_chat_key = schema_props.is_none()
                            || schema_props.is_some_and(|p| p.contains_key("defaultChatId"))
                            || obj.contains_key("defaultChatId");

                        if has_owner_user_key
                            && obj.get("ownerUserId").and_then(Value::as_str).unwrap_or("").is_empty()
                        {
                            obj.insert("ownerUserId".into(), json!(sender_id));
                            touched = true;
                        } else if has_owner_open_key
                            && obj.get("ownerOpenId").and_then(Value::as_str).unwrap_or("").is_empty()
                        {
                            obj.insert("ownerOpenId".into(), json!(sender_id));
                            touched = true;
                        }
                        if has_default_chat_key
                            && obj.get("defaultChatId").and_then(Value::as_str).unwrap_or("").is_empty()
                            && !channel_id.is_empty()
                        {
                            obj.insert("defaultChatId".into(), json!(channel_id));
                            touched = true;
                        }
                        if touched {
                            conn.updated_at = now_ms();
                            let _ = self.store.save_external_connector(&conn);
                            // Restart running managed connector so it reloads updated owner/defaultChat config
                            // in YCP_CONFIG_JSON immediately (and push binding metadata updates to live connectors).
                            if conn.enabled && conn.mode == "managed" && !conn.command.is_empty() {
                                let raw_tok = self.store.kv_get("_managed_tokens", &conn.id).ok().flatten();
                                self.invalidate_mcp_tools_cache(&conn.id);
                                self.ycp.start_managed(self.arc(), conn.clone(), raw_tok);
                            }
                        }
                    }
                }
                self.push_bindings_updated(cid);
                Ok(format!("Owner identity claimed for {sender_name} ({sender_id}) on {cid}"))
            }
            _ => {
                let chosen = option_id
                    .and_then(|oid| inter.options.iter().find(|o| o.id == oid).map(|o| o.label.clone()))
                    .unwrap_or_else(|| decision.to_string());
                Ok(format!("confirmed: {chosen}"))
            }
        }
    }

    /// Emit an inline `EventBody::BotInteraction` card to the Bot's chat session (and to the
    /// linked Task session belonging to the same Bot) so approvals appear and settle in place.
    pub(super) fn emit_interaction_card(&self, inter: &InteractionRow) {
        self.emit_interaction_card_with_fallback(inter, None);
    }

    fn emit_interaction_card_with_fallback(&self, inter: &InteractionRow, fallback_task_sid: Option<&str>) {
        let bot_sid = self
            .store
            .bot(&inter.bot_id)
            .ok()
            .and_then(|b| b.session.map(|s| s.session_id));
        let task_row = inter
            .task_id
            .as_deref()
            .and_then(|tid| self.store.task(tid).ok())
            .filter(|t| t.bot_id == inter.bot_id);
        let recorded_task_sid = inter
            .payload
            .get("_cardTaskSessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let task_owns_sid = |t: &crate::store::TaskRow, sid: &str| {
            t.session_id.as_deref() == Some(sid)
                || super::helpers::adopted_user_session_id(t) == Some(sid)
                || t.spec["priorSessions"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|p| p["sessionId"].as_str() == Some(sid)))
        };
        // Always anchor task card updates on the task session that originally received the card
        // (verified against task ownership) so in-place worktree upgrades settle the prior session
        // rather than emitting an orphan settled card into another session. When `_cardTaskSessionId`
        // is recorded, never fall back to `adopted_user_session_id` if that recorded session is gone
        // (e.g. a deleted Phase-2 upgraded worktree session must not emit a settled receipt into the
        // user's original Phase-1 standalone session).
        let task_sid = task_row.as_ref().and_then(|t| {
            if let Some(sid) = recorded_task_sid {
                task_owns_sid(t, sid).then_some(sid)
            } else {
                fallback_task_sid
                    .filter(|sid| task_owns_sid(t, sid))
                    .or(t.session_id.as_deref())
                    .or_else(|| super::helpers::adopted_user_session_id(t))
            }
        });
        if bot_sid.is_none() && task_sid.is_none() {
            return;
        }

        let draft_text = if inter.allow_edit {
            inter
                .payload
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            None
        };
        let mut meta_obj = serde_json::Map::new();
        if inter.kind == "claim_owner" {
            for k in ["connectorId", "connectorName", "senderId", "senderName", "sampleText"] {
                if let Some(v) = inter.payload.get(k) {
                    meta_obj.insert(k.into(), v.clone());
                }
            }
        }
        if let Some(t) = &task_row {
            meta_obj.insert("taskTitle".into(), json!(t.title));
            if let Some(br) = t
                .worktree
                .as_ref()
                .and_then(|w| w["branch"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                meta_obj.insert("branch".into(), json!(br));
            }
            if t.worktree.is_some() {
                meta_obj.insert("hasWorktree".into(), json!(true));
            }
        }
        if !meta_obj.contains_key("branch") {
            if let Some(br) = inter
                .payload
                .get("branch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                meta_obj.insert("branch".into(), json!(br));
            }
        }
        if !meta_obj.contains_key("hasWorktree") && inter.payload.get("hasWorktree").and_then(Value::as_bool) == Some(true)
        {
            meta_obj.insert("hasWorktree".into(), json!(true));
        }
        let meta = if meta_obj.is_empty() {
            None
        } else {
            Some(Value::Object(meta_obj))
        };

        let body = yi_proto::EventBody::BotInteraction {
            interaction_id: inter.id.clone(),
            bot_id: inter.bot_id.clone(),
            task_id: inter.task_id.clone(),
            interaction_kind: inter.kind.clone(),
            state: inter.state.as_str().to_string(),
            title: inter.title.clone(),
            summary: inter.summary.clone(),
            details: inter.details.clone(),
            draft_text,
            meta,
            options: inter
                .options
                .iter()
                .map(|o| yi_proto::BotInteractionOption {
                    id: o.id.clone(),
                    label: o.label.clone(),
                    style: o.style.clone(),
                })
                .collect(),
            allow_edit: inter.allow_edit,
            allow_always: inter.allow_always,
            created_at: Some(inter.created_at),
            expires_at: inter.expires_at,
            decision: inter.decision.clone(),
            option_id: inter.option_id.clone(),
            edited_text: inter.edited_text.clone(),
            comment: inter.comment.clone(),
            resolved_by: inter.resolved_by.clone(),
            result: inter.result.clone(),
            resolved_at: inter.resolved_at,
        };

        if let Some(sid) = bot_sid.as_deref() {
            let _ = self.backend.emit_session_event(sid, body.clone());
        }
        if let Some(tsid) = task_sid {
            if bot_sid.as_deref() != Some(tsid) {
                let _ = self.backend.emit_session_event(tsid, body);
            }
        }
    }

    /// Push `action="update"` to external connectors that sent interactive cards for `inter`,
    /// so cards in Feishu/Slack immediately reflect that the decision is completed.
    pub(super) async fn sync_interaction_cards(&self, inter: &InteractionRow, status_line: &str) {
        for r in &inter.external_refs {
            let Some(ext_mid) = r.external_message_id.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            let supports_update = self
                .ycp
                .live_of(&r.connector_id)
                .is_some_and(|l| l.has_capability("outbox.update"));
            if !supports_update {
                continue;
            }
            let binding_id = self
                .store
                .binding(&r.connector_id, &inter.bot_id)
                .ok()
                .flatten()
                .map(|b| b.id);
            let _ = self
                .enqueue_outbox(OutboxRow {
                    id: short_id("ob"),
                    idempotency_key: format!("update:{}:{}:{}", inter.id, r.connector_id, inter.state.as_str()),
                    connector_id: r.connector_id.clone(),
                    bot_id: Some(inter.bot_id.clone()),
                    binding_id,
                    action: "update".into(),
                    target: OutboxTarget {
                        thread_id: r.thread_id.clone(),
                        channel_id: r.channel_id.clone(),
                        reply_to_id: None,
                        external_message_id: Some(ext_mid.into()),
                    },
                    payload: OutboxPayload {
                        text: format!("{} — {}", inter.title, status_line),
                        format: "markdown".into(),
                        interaction: None,
                        attachments: vec![],
                        meta: json!({
                            "interactionId": inter.id,
                            "state": inter.state.as_str(),
                            "statusLine": status_line,
                        }),
                    },
                    ..Default::default()
                })
                .await;
        }
    }

    pub(super) async fn apply_task_answer(
        &self,
        task_id: &str,
        answer: &str,
        settle_decisions: bool,
    ) -> Result<()> {
        let mut t = self.store.task(task_id)?;
        if t.state != TaskState::NeedsYou {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.taskNotWaitingDecision",
                "Only a task waiting for your decision can be answered",
            )
            .into());
        }
        if t.manual {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "bots.taskTakenOverManually",
                "You have taken over this task manually; reply directly in the task session",
            )
            .into());
        }
        if t.spec["pendingBrief"].as_bool().unwrap_or(false) {
            self.send_to_task_inner(&mut t, String::new(), settle_decisions)
                .await?;
            return Ok(());
        }
        let summary_attr = attr(&truncate(answer, 120));
        if t.mode() == "repo" {
            let answer_saved = answer.to_string();
            let t = self
                .store
                .update_task(&t.id, move |fresh| {
                    if let Some(r) = fresh.last_report.as_mut().and_then(Value::as_object_mut) {
                        r.insert("answered".into(), json!(answer_saved));
                    } else {
                        fresh.last_report = Some(json!({"state": "blocked", "answered": answer_saved, "at": now_ms()}));
                    }
                    Ok(Some(fresh.clone()))
                })?
                .ok_or_else(|| anyhow!("Task not found"))?;
            self.store.resolve_attention(None, Some(&t.id), now_ms())?;
            self.push_trusted(
                &t.bot_id,
                format!(
                    "<owner event=\"task-answered\" task=\"{}\" summary=\"{summary_attr}\">The owner answered task \"{}\" ({}, mode: repo): {answer}\n\
                     If code edits are confirmed, call send_task(task_id: \"{}\", mode: \"worktree\", text: \"...\") to upgrade in place; \
                     otherwise call send_task or close_task.</owner>",
                    t.id, t.title, t.id, t.id
                ),
                true,
                TurnTrust::Review,
            );
        } else {
            self.send_to_task_inner(
                &mut t,
                format!("<owner event=\"task-answered\" summary=\"{summary_attr}\">Owner answered your question: {answer}</owner>"),
                settle_decisions,
            )
            .await?;
            self.push_trusted(
                &t.bot_id,
                format!(
                    "<owner event=\"task-answered\" task=\"{}\" summary=\"{summary_attr}\">Owner answered task \"{}\" ({}): {answer}</owner>",
                    t.id, t.title, t.id
                ),
                false,
                TurnTrust::Review,
            );
        }
        Ok(())
    }
}
