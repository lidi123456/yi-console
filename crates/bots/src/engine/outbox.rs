//! Transactional Outbox delivery: live WS/Stdio push, lease-based pull, ack/nack/extend,
//! automatic interactive-confirm fallback for plain-text connectors, and App notification channel.

use super::helpers::{now_ms, short_id, truncate};
use super::{Engine, OUTBOX_ATTEMPTS};
use crate::builtin::APP_INSTANCE;
use crate::store::{EventRow, InteractionState, OutboxRow, TaskRow};
use crate::ycp::protocol::{OutboxBotRef, OutboxEnvelope, OutboxPayload, OutboxTarget};
use anyhow::Result;
use serde_json::json;

const DEFAULT_LEASE_MS: i64 = 60_000;

impl Engine {
    /// Persist an outbox delivery idempotently, then dispatch immediately if the target connector is online
    /// (or handle synchronously for the built-in `"app"` channel).
    pub(super) async fn enqueue_outbox(&self, mut o: OutboxRow) -> OutboxRow {
        if o.connector_id == APP_INSTANCE {
            return self.enqueue_app_outbox(o);
        }

        let now = now_ms();
        if o.id.is_empty() {
            o.id = short_id("ob");
        }
        o.state = "pending".into();
        o.created_at = now;
        o.updated_at = now;
        o.next_at = now;

        if !self.store.outbox_add(&o).unwrap_or(false) {
            return self.store.outbox_by_key(&o.idempotency_key).unwrap_or(o);
        }
        self.changed();
        self.flush_connector_outbox(&o.connector_id).await;
        self.store.outbox_get(&o.id).unwrap_or(o)
    }

    /// Synchronously handle built-in `"app"` channel outbox deliveries.
    /// Interaction confirmations (`action == "confirm"` or `payload.interaction.is_some()`) are
    /// rejected before persistence with `state = "skipped"` and `attempts = 0` so they are never
    /// persisted as falsely `"sent"` and never duplicate `bots.interaction`.
    pub(super) fn enqueue_app_outbox(&self, mut o: OutboxRow) -> OutboxRow {
        let now = now_ms();
        if o.id.is_empty() {
            o.id = short_id("ob");
        }
        o.created_at = now;
        o.updated_at = now;
        o.next_at = now;

        // Defense-in-depth: interaction cards are delivered to the App via `bots.interaction`,
        // never duplicated through built-in `"app"` outbox `bots.notify`.
        if o.action == "confirm" || o.payload.interaction.is_some() {
            o.state = "skipped".into();
            o.attempts = 0;
            return o;
        }

        o.state = "sent".into();
        o.attempts = 1;
        if !self.store.outbox_add(&o).unwrap_or(false) {
            return self.store.outbox_by_key(&o.idempotency_key).unwrap_or(o);
        }
        let bot_name = o
            .bot_id
            .as_deref()
            .and_then(|id| self.store.bot(id).ok())
            .map(|b| b.config.name)
            .unwrap_or_else(|| "Yi Bot".into());
        let mut ev = json!({
            "type": "bots.notify",
            "botId": o.bot_id,
            "title": bot_name,
            "body": truncate(&o.payload.text, 300),
        });
        if let Some(meta) = o.payload.meta.as_object() {
            for key in ["attentionId", "taskId", "source", "sessionId"] {
                if let Some(val) = meta.get(key) {
                    if !val.is_null() {
                        ev[key] = val.clone();
                    }
                }
            }
        }
        self.backend.emit_bot_event(ev);
        o
    }

    /// Build a wire `OutboxEnvelope` for a leased row, applying graceful plain-text fallback when
    /// the connector did not declare `outbox.interactive`.
    pub(super) fn to_outbox_envelope(&self, row: &OutboxRow, supports_interactive: bool) -> OutboxEnvelope {
        let bot_id = row.bot_id.clone().unwrap_or_default();
        let bot_name = self
            .store
            .bot(&bot_id)
            .map(|b| b.config.name)
            .unwrap_or_else(|_| bot_id.clone());
        let binding_meta = if !bot_id.is_empty() {
            self.store
                .binding(&row.connector_id, &bot_id)
                .ok()
                .flatten()
                .map(|b| b.meta)
                .unwrap_or_else(|| json!({}))
        } else {
            json!({})
        };

        let mut action = row.action.clone();
        let mut payload = row.payload.clone();
        if action == "confirm" && !supports_interactive {
            // Graceful fallback to structured plain text with numbered choices and short interaction code
            action = "notify".into();
            if let Some(inter) = payload.interaction.take() {
                let mut text = format!("[{}] {}\n{}", inter.interaction_id, inter.title, inter.summary);
                if !inter.options.is_empty() {
                    text.push_str("\nOptions:");
                    for (idx, opt) in inter.options.iter().enumerate() {
                        text.push_str(&format!("\n  {}. {} ({})", idx + 1, opt.label, opt.id));
                    }
                }
                payload.text = text;
            }
        }

        OutboxEnvelope {
            outbox_id: row.id.clone(),
            idempotency_key: row.idempotency_key.clone(),
            lease_token: row.lease_token.clone().unwrap_or_default(),
            lease_expires_at: row.lease_expires_at.unwrap_or(0),
            attempt: row.attempts.max(1),
            bot: OutboxBotRef { id: bot_id, name: bot_name },
            binding_id: row.binding_id.clone(),
            binding_meta,
            action,
            target: row.target.clone(),
            payload,
            created_at: row.created_at,
        }
    }

    /// Push all due pending outbox items to an online external connector via `notifications/outbox/deliver`.
    pub async fn flush_connector_outbox(&self, connector_id: &str) {
        let Some(live) = self.ycp.live_of(connector_id) else { return };
        if !live.has_capability("outbox") {
            return;
        }
        let supports_interactive = live.has_capability("outbox.interactive");
        let now = now_ms();
        let Ok(rows) = self
            .store
            .outbox_lease(connector_id, None, 20, DEFAULT_LEASE_MS, OUTBOX_ATTEMPTS, now)
        else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        for (idx, row) in rows.iter().enumerate() {
            let env = self.to_outbox_envelope(row, supports_interactive);
            let params = serde_json::to_value(&env).unwrap_or_else(|_| json!({}));
            if live.notify("notifications/outbox/deliver", params).is_err() {
                // Release the failed row AND all remaining leased rows in this batch immediately.
                let _ = self.store.outbox_release_leases(&rows[idx..], now_ms());
                break;
            }
        }
        self.changed();
    }

    /// Connector-initiated `outbox/pull`.
    pub fn ycp_outbox_pull(
        &self,
        connector_id: &str,
        bot_id: Option<&str>,
        limit: usize,
        lease_sec: u64,
    ) -> Result<Vec<OutboxEnvelope>> {
        let supports_interactive = self
            .ycp
            .live_of(connector_id)
            .is_some_and(|l| l.has_capability("outbox.interactive"));
        let rows = self.store.outbox_lease(
            connector_id,
            bot_id,
            limit,
            (lease_sec as i64) * 1000,
            OUTBOX_ATTEMPTS,
            now_ms(),
        )?;
        Ok(rows
            .iter()
            .map(|r| self.to_outbox_envelope(r, supports_interactive))
            .collect())
    }

    /// Connector-initiated `outbox/ack`.
    pub async fn ycp_outbox_ack(
        &self,
        connector_id: &str,
        outbox_id: &str,
        lease_token: &str,
        external_message_id: Option<&str>,
    ) -> Result<bool> {
        let ok = self
            .store
            .outbox_ack(connector_id, outbox_id, lease_token, external_message_id, now_ms())?;
        if ok {
            if let Some(ext_id) = external_message_id {
                if let Ok(updated) = self.store.record_interaction_external_ref(outbox_id, ext_id) {
                    // If the interaction already resolved/rejected/expired before ack arrived,
                    // immediately enqueue a card status update so external cards never stay pending.
                    for inter in updated {
                        if inter.state != InteractionState::Pending {
                            let actor = inter.resolved_by.as_deref().unwrap_or("owner");
                            let status_line = match inter.state {
                                InteractionState::Rejected => format!("Rejected by {actor}"),
                                InteractionState::Expired => "Expired (no response in time)".into(),
                                InteractionState::Resolved => match (inter.decision.as_deref(), inter.option_id.as_deref()) {
                                    (Some("option"), Some(o)) => format!("Confirmed ({o}) by {actor}"),
                                    (Some("allow_always"), _) => format!("Always allowed by {actor}"),
                                    _ => format!("Approved by {actor}"),
                                },
                                InteractionState::Pending => continue,
                            };
                            self.sync_interaction_cards(&inter, &status_line).await;
                        }
                    }
                }
            }
            self.changed();
        }
        Ok(ok)
    }

    /// Connector-initiated `outbox/nack`.
    pub fn ycp_outbox_nack(
        &self,
        connector_id: &str,
        outbox_id: &str,
        lease_token: &str,
        disposition: &str,
        retry_after_sec: Option<u64>,
        error: &str,
    ) -> Result<bool> {
        let updated = self.store.outbox_nack(
            connector_id,
            outbox_id,
            lease_token,
            disposition,
            retry_after_sec,
            error,
            OUTBOX_ATTEMPTS,
            now_ms(),
        )?;
        if let Some(row) = updated {
            if row.state == "failed" && matches!(row.action.as_str(), "reply" | "send") {
                if let Some(bid) = &row.bot_id {
                    self.system_attention(
                        bid,
                        &format!(
                            "Outbound {} failed on {}: {}",
                            row.action,
                            row.connector_id,
                            truncate(&row.payload.text, 160)
                        ),
                        "low",
                    );
                }
            }
            self.changed();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Build a reply acknowledgement outbox row for a newly spawned task when the source connector
    /// has an enabled binding granting `outbox:write`.
    pub(super) fn ack_row(&self, t: &TaskRow, e: &EventRow, text: &str) -> Option<OutboxRow> {
        if self.store.external_connector(&e.connector_id).is_err() {
            return None;
        }
        let binding = self.store.binding(&e.connector_id, &t.bot_id).ok().flatten()?;
        if !binding.enabled || !binding.scopes.iter().any(|s| s == "outbox:write") {
            return None;
        }
        let now = now_ms();
        let stream_meta = self
            .consume_stream_for_reply(&t.bot_id, &e.id)
            .unwrap_or_else(|| json!({}));
        Some(OutboxRow {
            id: short_id("ob"),
            idempotency_key: format!("ack:{}", t.id),
            connector_id: e.connector_id.clone(),
            bot_id: Some(t.bot_id.clone()),
            binding_id: Some(binding.id),
            action: "reply".into(),
            target: OutboxTarget {
                thread_id: Some(e.thread.clone()),
                channel_id: (!e.channel_id.is_empty()).then(|| e.channel_id.clone()),
                reply_to_id: Some(e.event_key.clone()),
                external_message_id: None,
            },
            payload: OutboxPayload {
                text: truncate(text, 500),
                format: "plain".into(),
                interaction: None,
                attachments: vec![],
                meta: stream_meta,
            },
            state: "pending".into(),
            next_at: now,
            created_at: now,
            updated_at: now,
            ..Default::default()
        })
    }
}
