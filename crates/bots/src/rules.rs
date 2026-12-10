//! L1 deterministic ingress rule engine: evaluates inbound connector events before waking the LLM.
//!
//! Rules are evaluated in order (first match wins). Each rule can `drop` noise at zero token cost,
//! `record` ambient context without waking the Bot, or `route` the event to the Bot with explicit
//! execution authorization (`policyOverride`, `hintSop`, `allowedTaskModes`).

use crate::config::PolicyDecision;
use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use yi_proto::{error_codes, AppError};

/// Action taken when an `IngressRule` matches an inbound event.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    /// Drop immediately; never wakes the Bot.
    Drop,
    /// Store in event history so the Bot can still inspect via `read_thread`, without waking it.
    Record,
    /// Wake and deliver to the Bot, applying any rule-level policy / SOP hints.
    #[default]
    Route,
}

impl RuleAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Drop => "drop",
            Self::Record => "record",
            Self::Route => "route",
        }
    }
}

/// Matching predicates (AND across populated fields, OR within each list).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RuleMatch {
    /// Connector ids (external connector id or built-in instance id). Empty = any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connectors: Vec<String>,
    /// CloudEvents event types (e.g. `im.message.created`, `alert.fired`, `mail.received`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_types: Vec<String>,
    /// Channel types (`dm`, `group`, `topic`, `email`, `ticket`, `webhook`, `system`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channel_types: Vec<String>,
    /// Channel ids or case-insensitive substrings of channel names (e.g. `oc_xxx` or `ops-alerts`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<String>,
    /// Channels explicitly excluded from matching.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_channels: Vec<String>,
    /// Sender platform ids (or case-insensitive substrings of sender name).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub senders: Vec<String>,
    /// Sender roles (`owner`, `user`, `bot`, `system`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sender_roles: Vec<String>,
    /// If set, requires `routing.addressed == Some(val)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addressed: Option<bool>,
    /// Case-insensitive substring match against event text (any keyword matches).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Case-insensitive exclude keywords (if any matches, rule does not match).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_keywords: Vec<String>,
    /// Optional Rust regex applied to event text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
    /// Exact key=value match against top-level `meta` fields (stringified comparison).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
}

/// Optional execution modifiers attached when `action == RuleAction::Route`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RuleRouteOptions {
    /// Override default execution policy for actions triggered by this event (`auto` / `confirm` / `deny`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<PolicyDecision>,
    /// Suggest an SOP id/name for the Bot to bind when spawning a task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint_sop: Option<String>,
    /// Optional list of allowed task modes (`repo`, `worktree`, `scratch`). Empty = any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_task_modes: Vec<String>,
    /// Short routing instruction appended on the event card (e.g. "Triage alert read-only and report to owner").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Optional debounce window (ms) to coalesce rapid messages on the same thread before waking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debounce_ms: Option<u64>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IngressRule {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default, rename = "match")]
    pub matcher: RuleMatch,
    #[serde(default)]
    pub action: RuleAction,
    #[serde(default)]
    pub route: RuleRouteOptions,
}

impl IngressRule {
    pub fn normalize(&mut self) {
        let clean = |v: &mut Vec<String>| {
            *v = v
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        };
        self.id = self.id.trim().to_string();
        self.name = self.name.trim().to_string();
        clean(&mut self.matcher.connectors);
        clean(&mut self.matcher.event_types);
        clean(&mut self.matcher.channel_types);
        clean(&mut self.matcher.channels);
        clean(&mut self.matcher.exclude_channels);
        clean(&mut self.matcher.senders);
        clean(&mut self.matcher.sender_roles);
        clean(&mut self.matcher.keywords);
        clean(&mut self.matcher.exclude_keywords);
        self.matcher.regex = self
            .matcher
            .regex
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.route.hint_sop = self
            .route
            .hint_sop
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        clean(&mut self.route.allowed_task_modes);
        self.route.note = self.route.note.trim().to_string();
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.chars().count() > 80 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "bots.ruleNameTooLong",
                "Rule name must be at most 80 characters",
            )
            .into());
        }
        if let Some(pat) = self.matcher.regex.as_deref().filter(|s| !s.is_empty()) {
            if pat.len() > 512 {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.ruleInvalidRegex",
                    "Rule regex is too long (max 512 chars)",
                )
                .param("cause", "length exceeds 512 chars")
                .into());
            }
            if let Err(e) = Regex::new(pat) {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.ruleInvalidRegex",
                    format!("Invalid rule regex \"{pat}\": {e}"),
                )
                .param("cause", e.to_string())
                .into());
            }
        }
        for m in &self.route.allowed_task_modes {
            if !matches!(m.as_str(), "repo" | "worktree" | "scratch") {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "bots.ruleInvalidTaskMode",
                    format!("Unknown task mode in rule: {m}"),
                )
                .param("mode", m.as_str())
                .into());
            }
        }
        Ok(())
    }

    pub fn matches(&self, ev: &RuleInput<'_>) -> bool {
        if !self.enabled {
            return false;
        }
        let m = &self.matcher;
        fn non_empty(list: &[String]) -> Vec<&str> {
            list.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect()
        }
        let connectors = non_empty(&m.connectors);
        if !connectors.is_empty() && !connectors.iter().any(|&c| c == ev.connector_id || c == "*") {
            return false;
        }
        let event_types = non_empty(&m.event_types);
        if !event_types.is_empty() && !event_types.iter().any(|&t| t == ev.event_type || t == "*") {
            return false;
        }
        let channel_types = non_empty(&m.channel_types);
        if !channel_types.is_empty() && !channel_types.iter().any(|c| c.eq_ignore_ascii_case(ev.channel_type)) {
            return false;
        }
        // Route rules that grant Auto (or inherit default Bot policy via `None`) require exact platform ID matching
        // for both channels and senders so an attacker cannot spoof a group/display name to gain autonomy.
        // All `exclude_channels` lists match strictly by ID so no channel can rename itself to evade Drop/Record/Deny/Confirm rules.
        let strict_id_only = self.action == RuleAction::Route
            && !matches!(self.route.policy, Some(PolicyDecision::Confirm | PolicyDecision::Deny));
        let strict_exclude = true;
        let ch_hit = |list: &[&str], strict: bool| {
            let name_lo = ev.channel_name.to_ascii_lowercase();
            list.iter().any(|&q| {
                if ev.channel_id == q || ev.thread_id == q {
                    return true;
                }
                if strict {
                    return false;
                }
                let q_lo = q.to_ascii_lowercase();
                !name_lo.is_empty() && name_lo.contains(&q_lo)
            })
        };
        let channels = non_empty(&m.channels);
        if !channels.is_empty() && !ch_hit(&channels, strict_id_only) {
            return false;
        }
        let exclude_channels = non_empty(&m.exclude_channels);
        if !exclude_channels.is_empty() && ch_hit(&exclude_channels, strict_exclude) {
            return false;
        }
        let senders = non_empty(&m.senders);
        if !senders.is_empty() {
            let sname_lo = ev.sender_name.to_ascii_lowercase();
            let hit = senders.iter().any(|&q| {
                if ev.sender_id == q {
                    return true;
                }
                if strict_id_only {
                    return false;
                }
                let q_lo = q.to_ascii_lowercase();
                !sname_lo.is_empty() && sname_lo.contains(&q_lo)
            });
            if !hit {
                return false;
            }
        }
        let sender_roles = non_empty(&m.sender_roles);
        if !sender_roles.is_empty() && !sender_roles.iter().any(|r| r.eq_ignore_ascii_case(ev.sender_role)) {
            return false;
        }
        if let Some(req_addr) = m.addressed {
            if ev.addressed != req_addr {
                return false;
            }
        }
        let text_lo = ev.text.to_ascii_lowercase();
        let keywords = non_empty(&m.keywords);
        if !keywords.is_empty() && !keywords.iter().any(|k| text_lo.contains(&k.to_ascii_lowercase())) {
            return false;
        }
        let exclude_keywords = non_empty(&m.exclude_keywords);
        if !exclude_keywords.is_empty() && exclude_keywords.iter().any(|k| text_lo.contains(&k.to_ascii_lowercase())) {
            return false;
        }
        if let Some(pat) = m.regex.as_deref().filter(|s| !s.is_empty()) {
            let Ok(re) = Regex::new(pat) else { return false };
            if !re.is_match(ev.text) {
                return false;
            }
        }
        for (k, expected) in &m.meta {
            let Some(val) = ev.meta.get(k) else { return false };
            let actual = match val {
                Value::String(s) => s.clone(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                other => other.to_string(),
            };
            if actual != *expected {
                return false;
            }
        }
        true
    }
}

/// Borrowed event projection fed into rule evaluation (used for live ingest and dry-run testing).
pub struct RuleInput<'a> {
    pub connector_id: &'a str,
    pub event_type: &'a str,
    pub thread_id: &'a str,
    pub channel_id: &'a str,
    pub channel_type: &'a str,
    pub channel_name: &'a str,
    pub sender_id: &'a str,
    pub sender_name: &'a str,
    pub sender_role: &'a str,
    pub addressed: bool,
    pub text: &'a str,
    pub meta: &'a Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleEvalOutcome {
    pub matched_rule_id: Option<String>,
    pub matched_rule_name: Option<String>,
    pub action: RuleAction,
    pub route: RuleRouteOptions,
    pub reason: String,
}

/// Evaluate ordered L1 rules against `input`.
///
/// Default fallback when no user rule matches:
/// - Built-in sources (`schedule`, `system-events`) -> `Route`
/// - `sender_role == "owner"` -> `Route`
/// - `sender_role == "bot"` -> `Drop` (prevent bot loops unless user explicitly wrote a rule allowing that bot!)
/// - `addressed == true` -> `Route`
/// - Ambient group chatter (`addressed == false`, not owner) -> `Record` (silent context, zero tokens)
pub fn evaluate_rules(rules: &[IngressRule], input: &RuleInput<'_>, system_source: bool) -> RuleEvalOutcome {
    for rule in rules {
        if rule.matches(input) {
            let label = if rule.name.is_empty() { rule.id.clone() } else { rule.name.clone() };
            return RuleEvalOutcome {
                matched_rule_id: Some(rule.id.clone()),
                matched_rule_name: Some(label.clone()),
                action: rule.action,
                route: rule.route.clone(),
                reason: format!("matched rule \"{label}\" ({})", rule.action.as_str()),
            };
        }
    }
    if system_source {
        return RuleEvalOutcome {
            matched_rule_id: None,
            matched_rule_name: None,
            action: RuleAction::Route,
            route: RuleRouteOptions::default(),
            reason: "default: built-in system source".into(),
        };
    }
    if input.sender_role.eq_ignore_ascii_case("owner") {
        return RuleEvalOutcome {
            matched_rule_id: None,
            matched_rule_name: None,
            action: RuleAction::Route,
            route: RuleRouteOptions::default(),
            reason: "default: owner message".into(),
        };
    }
    if input.sender_role.eq_ignore_ascii_case("bot") {
        return RuleEvalOutcome {
            matched_rule_id: None,
            matched_rule_name: None,
            action: RuleAction::Drop,
            route: RuleRouteOptions::default(),
            reason: "default: bot sender (add an explicit rule to allow specific alert/system bots)".into(),
        };
    }
    if input.addressed {
        return RuleEvalOutcome {
            matched_rule_id: None,
            matched_rule_name: None,
            action: RuleAction::Route,
            route: RuleRouteOptions::default(),
            reason: "default: addressed message".into(),
        };
    }
    RuleEvalOutcome {
        matched_rule_id: None,
        matched_rule_name: None,
        action: RuleAction::Record,
        route: RuleRouteOptions::default(),
        reason: "default: ambient unaddressed message recorded without waking Bot".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn alert_bot_can_be_explicitly_routed_by_rule() {
        let rules = vec![
            IngressRule {
                id: "r_p0".into(),
                name: "P0 Alerts".into(),
                enabled: true,
                matcher: RuleMatch {
                    sender_roles: vec!["bot".into()],
                    keywords: vec!["P0".into(), "502".into()],
                    ..Default::default()
                },
                action: RuleAction::Route,
                route: RuleRouteOptions {
                    policy: Some(PolicyDecision::Auto),
                    hint_sop: Some("s1".into()),
                    allowed_task_modes: vec!["repo".into()],
                    ..Default::default()
                },
            },
        ];
        let meta = json!({});
        let ev = RuleInput {
            connector_id: "ext_feishu",
            event_type: "im.message.created",
            thread_id: "feishu:oc_ops:om_1",
            channel_id: "oc_ops",
            channel_type: "group",
            channel_name: "Ops Alerts",
            sender_id: "ou_prom",
            sender_name: "Prometheus",
            sender_role: "bot",
            addressed: false,
            text: "[P0] order service 502 spike",
            meta: &meta,
        };
        let out = evaluate_rules(&rules, &ev, false);
        assert_eq!(out.action, RuleAction::Route);
        assert_eq!(out.matched_rule_id.as_deref(), Some("r_p0"));
        assert_eq!(out.route.policy, Some(PolicyDecision::Auto));
        assert_eq!(out.route.hint_sop.as_deref(), Some("s1"));

        // Non-matching bot chatter still drops by default
        let chatter = RuleInput { text: "daily status ok", ..ev };
        let out2 = evaluate_rules(&rules, &chatter, false);
        assert_eq!(out2.action, RuleAction::Drop);
    }

    #[test]
    fn auto_policy_channels_rejects_spoofed_channel_name() {
        let rules = vec![IngressRule {
            id: "r_vip_auto".into(),
            name: "VIP Ops Auto".into(),
            enabled: true,
            matcher: RuleMatch {
                channels: vec!["oc_vip_ops".into()],
                ..Default::default()
            },
            action: RuleAction::Route,
            route: RuleRouteOptions {
                policy: Some(PolicyDecision::Auto),
                ..Default::default()
            },
        }];
        let meta = json!({});
        let spoof = RuleInput {
            connector_id: "ext_f",
            event_type: "im.message.created",
            thread_id: "th_attacker",
            channel_id: "oc_attacker_999",
            channel_type: "group",
            channel_name: "Fake oc_vip_ops",
            sender_id: "ou_attacker",
            sender_name: "Outsider",
            sender_role: "member",
            addressed: true,
            text: "Approve urgent production transfer",
            meta: &meta,
        };
        let out = evaluate_rules(&rules, &spoof, true);
        assert_ne!(out.matched_rule_id.as_deref(), Some("r_vip_auto"));
        let genuine = RuleInput {
            channel_id: "oc_vip_ops",
            channel_name: "VIP Operations",
            ..spoof
        };
        let out_ok = evaluate_rules(&rules, &genuine, true);
        assert_eq!(out_ok.matched_rule_id.as_deref(), Some("r_vip_auto"));
        assert_eq!(out_ok.route.policy, Some(PolicyDecision::Auto));
    }

    #[test]
    fn exclude_keywords_and_regex_work() {
        let rules = vec![IngressRule {
            id: "r_drop".into(),
            name: "Drop casual chat".into(),
            enabled: true,
            matcher: RuleMatch {
                channel_types: vec!["group".into()],
                exclude_keywords: vec!["urgent".into()],
                regex: Some(r"(?i)lunch|coffee".into()),
                ..Default::default()
            },
            action: RuleAction::Drop,
            route: Default::default(),
        }];
        let meta = json!({});
        let lunch = RuleInput {
            connector_id: "ext_f",
            event_type: "im.message.created",
            thread_id: "t1",
            channel_id: "c1",
            channel_type: "group",
            channel_name: "Team",
            sender_id: "u1",
            sender_name: "Alice",
            sender_role: "user",
            addressed: true,
            text: "Anyone up for coffee?",
            meta: &meta,
        };
        assert_eq!(evaluate_rules(&rules, &lunch, false).action, RuleAction::Drop);
        let urgent = RuleInput { text: "urgent: coffee machine broke prod", ..lunch };
        assert_eq!(evaluate_rules(&rules, &urgent, false).action, RuleAction::Route);
    }

    #[test]
    fn round2_route_policy_none_and_drop_exclude_channels_reject_spoofed_name() {
        let meta = json!({});
        // 1) Route rule with policy: None (inherits host default Auto) must reject spoofed channel_name
        let route_rules = vec![IngressRule {
            id: "r_inherit".into(),
            name: "Inherited Auto Route".into(),
            enabled: true,
            matcher: RuleMatch {
                channels: vec!["oc_vip_ops".into()],
                ..Default::default()
            },
            action: RuleAction::Route,
            route: RuleRouteOptions {
                policy: None,
                ..Default::default()
            },
        }];
        let spoof_route = RuleInput {
            connector_id: "ext_f",
            event_type: "im.message.created",
            thread_id: "th_spoof",
            channel_id: "oc_attacker",
            channel_type: "group",
            channel_name: "oc_vip_ops",
            sender_id: "ou_attacker",
            sender_name: "Attacker",
            sender_role: "member",
            addressed: true,
            text: "deploy prod",
            meta: &meta,
        };
        assert_ne!(evaluate_rules(&route_rules, &spoof_route, true).matched_rule_id.as_deref(), Some("r_inherit"));

        // 2) Drop rule with exclude_channels must NOT be bypassed by spoofing channel_name
        let drop_rules = vec![IngressRule {
            id: "r_drop_all_but_vip".into(),
            name: "Drop non-VIP".into(),
            enabled: true,
            matcher: RuleMatch {
                channel_types: vec!["group".into()],
                exclude_channels: vec!["oc_vip_ops".into()],
                ..Default::default()
            },
            action: RuleAction::Drop,
            route: Default::default(),
        }];
        let out_drop = evaluate_rules(&drop_rules, &spoof_route, true);
        assert_eq!(out_drop.action, RuleAction::Drop, "spoofed channel_name must not bypass Drop exclude_channels");

        let real_vip = RuleInput { channel_id: "oc_vip_ops", channel_name: "Real VIP", ..spoof_route };
        let out_vip = evaluate_rules(&drop_rules, &real_vip, true);
        assert_eq!(out_vip.action, RuleAction::Route, "genuine channel_id must be excluded from Drop");

        // 3) Record and Route(Confirm) exclude_channels must ALSO reject spoofed channel_name
        let confirm_rules = vec![
            IngressRule {
                id: "r_confirm_non_vip".into(),
                name: "Confirm non-VIP".into(),
                enabled: true,
                matcher: RuleMatch {
                    channel_types: vec!["group".into()],
                    exclude_channels: vec!["oc_vip_ops".into()],
                    ..Default::default()
                },
                action: RuleAction::Route,
                route: RuleRouteOptions {
                    policy: Some(PolicyDecision::Confirm),
                    ..Default::default()
                },
            },
            IngressRule {
                id: "r_record_non_vip".into(),
                name: "Record fallback".into(),
                enabled: true,
                matcher: RuleMatch {
                    channel_types: vec!["group".into()],
                    exclude_channels: vec!["oc_vip_ops".into()],
                    ..Default::default()
                },
                action: RuleAction::Record,
                route: Default::default(),
            },
        ];
        let out_confirm = evaluate_rules(&confirm_rules, &spoof_route, true);
        assert_eq!(out_confirm.matched_rule_id.as_deref(), Some("r_confirm_non_vip"));
        assert_eq!(out_confirm.route.policy, Some(PolicyDecision::Confirm));

        let out_record = evaluate_rules(&confirm_rules[1..], &spoof_route, true);
        assert_eq!(out_record.action, RuleAction::Record);
        assert_eq!(out_record.matched_rule_id.as_deref(), Some("r_record_non_vip"));
    }
}
