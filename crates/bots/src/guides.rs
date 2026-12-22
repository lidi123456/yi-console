//! On-demand operational manuals for Bot and Task sessions (`bot_guide`, `task_guide`, `sop_get`).

use crate::config::{BotConfig, Sop};
use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::{json, Value};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuideEntry {
    pub topic: String,
    pub title: String,
    pub summary: String,
    pub chars: usize,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ConnectorGuide {
    pub id: String,
    pub name: String,
    pub capabilities: Vec<String>,
    pub prompt_hint: Option<String>,
}

fn entry(topic: &str, title: &str, summary: &str, content: String) -> GuideEntry {
    let chars = content.chars().count();
    GuideEntry {
        topic: topic.into(),
        title: title.into(),
        summary: summary.into(),
        chars,
        content,
    }
}

pub fn bot_guide_topics(c: &BotConfig, connectors: &[ConnectorGuide]) -> Vec<GuideEntry> {
    let mut list = vec![
        entry("config", "Configuration & Policy", "update_config, action policy, owners, SOPs, memories", BOT_CONFIG_GUIDE.into()),
        entry("rules", "L1 Ingress Rules", "Deterministic zero-token filtering, alert-bot routing, test_rules", BOT_RULES_GUIDE.into()),
        entry("onboarding", "New Bot Setup", "Interactive setup of connectors, rules, and autonomy", bot_onboarding_guide(c)),
        entry("review", "SOP Pre-Review & Upgrades", "reviewing reports, waiting fallback, repo->worktree upgrades", BOT_REVIEW_GUIDE.into()),
    ];
    for conn in connectors {
        if let Some(hint) = conn.prompt_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let mut body = hint.to_string();
            if conn.capabilities.iter().any(|x| x == "mcp") {
                body.push_str("\nThis connector exposes standard MCP server(s): discover servers and schemas progressively via `yi_mcp` (`mcp_guide`) and invoke with `mcp_call`.");
            }
            if conn.capabilities.iter().any(|x| x == "outbox.interactive") {
                body.push_str("\nThis connector supports interactive confirmation cards for `ask_confirm` and `confirm` policy gates.");
            }
            list.push(entry(
                &format!("connector:{}", conn.id),
                &format!("Connector: {}", conn.name),
                &conn.capabilities.join(", "),
                body,
            ));
        }
    }
    list
}

pub fn render_bot_guide(topic: &str, c: &BotConfig, connectors: &[ConnectorGuide]) -> Result<Value> {
    let t = topic.trim();
    if t.is_empty() {
        bail!("Missing `topic`; expected config, rules, onboarding, review, connector:<id>, or all");
    }
    let entries = bot_guide_topics(c, connectors);
    if t == "all" {
        let body = entries
            .iter()
            .map(|e| format!("## {} (`{}`)\n{}", e.title, e.topic, e.content))
            .collect::<Vec<_>>()
            .join("\n\n");
        return Ok(json!({"topic": "all", "version": VERSION, "content": body}));
    }
    let found = entries.iter().find(|e| e.topic == t).ok_or_else(|| {
        let avail: Vec<&str> = entries.iter().map(|e| e.topic.as_str()).collect();
        anyhow!("Unknown bot_guide topic `{t}`; valid topics: {}", avail.join(", "))
    })?;
    Ok(json!({"topic": found.topic, "version": VERSION, "content": found.content}))
}

pub fn task_guide_topics() -> Vec<GuideEntry> {
    vec![
        entry("work", "Work Rules & Platform Conventions", "Workspace boundaries, UTF-8, toolchain approval", TASK_WORK_GUIDE.into()),
        entry("browser", "AI Browser Guardrails", "Using yi_browser safely for research and web apps", TASK_BROWSER_GUIDE.into()),
        entry("desktop", "Computer Use Guardrails", "Sign-in/CAPTCHA/hard-to-undo checkpoints", TASK_DESKTOP_GUIDE.into()),
    ]
}

pub fn render_task_guide(topic: &str) -> Result<Value> {
    let t = topic.trim();
    let body = match t {
        "work" => TASK_WORK_GUIDE.to_string(),
        "browser" => TASK_BROWSER_GUIDE.to_string(),
        "desktop" => TASK_DESKTOP_GUIDE.to_string(),
        "all" => [TASK_WORK_GUIDE, TASK_BROWSER_GUIDE, TASK_DESKTOP_GUIDE].join("\n\n"),
        other => bail!("Unknown task_guide topic `{other}`; valid topics: work, browser, desktop, all"),
    };
    Ok(json!({"topic": t, "version": VERSION, "content": body}))
}

pub fn render_sop_get(sops: &[Sop], id: Option<&str>, reference: Option<&str>) -> Result<Value> {
    let id_q = id.map(str::trim).filter(|s| !s.is_empty());
    let ref_q = reference.map(str::trim).filter(|s| !s.is_empty());
    let Some(q) = id_q else {
        let items: Vec<Value> = sops
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "version": s.version.max(1),
                    "enabled": s.enabled,
                    "when": s.when,
                    "hasAskHuman": !s.ask_human.trim().is_empty(),
                    "hasDelivery": !s.delivery.trim().is_empty(),
                    "references": s.references.iter().map(|r| json!({"slug": r.slug, "title": r.title, "when": r.when})).collect::<Vec<_>>(),
                })
            })
            .collect();
        return Ok(json!({"version": VERSION, "sops": items}));
    };
    let sop = sops
        .iter()
        .find(|s| s.id == q || s.name.eq_ignore_ascii_case(q))
        .ok_or_else(|| anyhow!("Unknown SOP `{q}`"))?;
    if let Some(slug) = ref_q {
        let r = sop
            .references
            .iter()
            .find(|r| r.slug.eq_ignore_ascii_case(slug))
            .ok_or_else(|| anyhow!("Unknown reference `{slug}` in SOP `{}`", sop.id))?;
        return Ok(json!({
            "id": sop.id, "name": sop.name, "version": sop.version.max(1), "enabled": sop.enabled,
            "reference": {"slug": r.slug, "title": r.title, "when": r.when, "content": r.content}
        }));
    }
    Ok(json!({
        "id": sop.id, "name": sop.name, "version": sop.version.max(1), "enabled": sop.enabled,
        "when": sop.when, "how": sop.how, "askHuman": sop.ask_human, "delivery": sop.delivery,
        "references": sop.references.iter().map(|r| json!({"slug": r.slug, "title": r.title, "when": r.when})).collect::<Vec<_>>(),
    }))
}

const BOT_CONFIG_GUIDE: &str = "\
# Configuration Guide (`yi_bot`)

1. Inspect current config with `get_config`, plus `list_connectors` / `list_tools` / `list_models`.
2. Save via `update_config(changes, reason)` using JSON merge patch (arrays replace as a whole, so preserve existing IDs).
3. Knowledge split:
   - `prompt.role` / `communication` / `delivery`: baseline behavior across all work.
   - `rules`: deterministic L1 ingress filters (drop/record/route before LLM).
   - `policy`: default autonomy matrix (`auto` / `confirm` / `deny`) for replies, sends, tasks, and tools.
   - `owners`: authorized platform user IDs per connector who may approve interactions remotely (e.g. Feishu `ou_...`).
   - `sops`: reusable per-scenario workflows (`when`, `how`, `askHuman`, `delivery`, `references`).
   - `memory_save`: durable facts, people/chat mappings, style preferences, repo pitfalls.";

const BOT_RULES_GUIDE: &str = "\
# L1 Ingress Rules Guide

Rules run in order before the LLM sees an event (first match wins, zero tokens for `drop` / `record`):
- `match` fields (AND across fields, OR inside arrays): `connectors`, `eventTypes`, `channelTypes` (`dm`/`group`/`topic`/`email`/`ticket`/`system`), `channels` (id or name substring), `excludeChannels`, `senders`, `senderRoles` (`owner`/`user`/`bot`/`system`), `addressed` (`true`/`false`), `keywords`, `excludeKeywords`, `regex`, `meta`.
- `action`: `drop` | `record` | `route`.
- `route` options: `policy` (`auto`/`confirm`/`deny`), `hintSop`, `allowedTaskModes` (`repo`/`worktree`/`scratch`), `note`, `debounceMs`.
- Alert/system bots (`senderRoles: [\"bot\"]`) are dropped by default to prevent loops; add an explicit `route` rule matching their channel/keywords to automate alert triage safely (e.g., `allowedTaskModes: [\"repo\"]`).
- Always test complex rule changes with `test_rules(rules)` before saving.";

fn bot_onboarding_guide(c: &BotConfig) -> String {
    format!(
        "# Onboarding Guide\n\n\
1. Call `list_connectors` and `get_config` to see what external/built-in connectors are already connected.\n\
2. Summarize the owner's role concisely and propose: (a) which connectors to bind/subscribe, (b) L1 filtering rules so noise costs zero tokens, (c) what should run `auto` vs `confirm`, and (d) their platform owner ID if they want to confirm cards from Feishu/IM.\n\
3. Keep questions focused (1-2 per turn with recommended defaults). Apply via `update_config` once they confirm. Current default task tool: `{}`.",
        c.task.tool
    )
}

const BOT_REVIEW_GUIDE: &str = "\
# SOP Pre-Review & Upgrade Playbook

- On `<report state=\"reviewing\">`: fetch `sop_get(id)` to check `delivery`. If gaps exist, `send_task` with concrete feedback; if satisfied, call `accept_ready` (silent by default; pass `notify=true` only when explicit owner acceptance is required); if no further review is needed, relay outcome and `close_task(result=\"done\")`.
- On `<interaction kind=\"task_decision\">` resolved for a `repo` task: if owner approved code changes, upgrade in place with `send_task(task_id, mode=\"worktree\", text=\"...\")`; otherwise continue read-only or `close_task`.
- In direct owner turns, use `cleanup_tasks` (supports `delete_records: true`, `dry_run: true`, and `recheck_kept_worktrees: true`) to batch clean ended task sessions and clean merged worktrees—and optionally permanently delete clean ended task records—while preserving adopted user sessions, pending confirmations, and dirty/unmerged worktrees (and their records).";

const TASK_WORK_GUIDE: &str = "\
# Task Work Guidelines

- Keep all file mutations inside your assigned working directory (`worktree` or `scratch`).
- On Windows, write text files in UTF-8 without BOM.
- Never install global packages or toolchains without owner approval (`report(state=\"blocked\")` with exact commands).";

const TASK_BROWSER_GUIDE: &str = "\
# AI Browser Guidelines (`yi_browser`)

- Use `browser_guide(topic?, action?)` to discover browser actions/schemas and `browser_call(action, args?)` to execute them.
- Use `yi_browser` snapshots and refs for reading web pages, dashboards, docs, and web apps.
- Before submitting irreversible web forms (payments, deletes, sending external messages, changing permissions), stop and `report(state=\"blocked\")` with concrete options so the owner confirms first.";

const TASK_DESKTOP_GUIDE: &str = "\
# Computer Use Guidelines (`yi_computer_use`)

- Use `desktop_guide(topic?, action?)` to discover desktop actions/schemas and `desktop_call(action, args?)` to execute them.
- Always inspect current desktop state before clicking or typing, especially after resuming from `blocked`.
- Never enter passwords, bypass CAPTCHAs, or perform irreversible destructive desktop actions without owner confirmation (`report(state=\"blocked\")`).";
