//! Connector-declared multi-level domain partitioning and compact progressive-disclosure directory
//! rendering for external MCP servers (`yi_mcp` / `mcp_guide`).
//!
//! Design principle: connectors own their own domain rules and attach explicit domain metadata via
//! MCP tool `annotations` (`yiDomain` -> `domain` -> `category`). The core daemon never maintains
//! heuristic verb/noun guessing tables:
//! - When a server's tools declare domains, L1 (`mcp_guide(server)` for `> 15` tools) returns a
//!   domain-grouped overview strictly `< 3584` bytes via round-robin water-filling, and L2 supports
//!   `domain` drill-down.
//! - When a server's tools declare no domains at all, L1 (`> 15` tools) returns a flat compact
//!   `< 3584`-byte directory with zero fabricated domains and guides `query` / `tool` / `tools`.

use crate::ycp::mcp_client::McpToolInfo;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// Servers with strictly more than this many tools return a compact L1 overview on `mcp_guide(server)`.
pub const DOMAIN_SPLIT_THRESHOLD: usize = 15;
/// Fallback domain bucket for unannotated tools on a partially-annotated server.
pub const OTHER_DOMAIN: &str = "other";
/// Target byte budget for L1 overviews (strictly `< 3584` bytes).
pub const MAX_L1_DIRECTORY_BYTES: usize = 3500;
/// Maximum number of tools that may be requested in a single `mcp_guide(server, tools=[...])` call.
pub const MAX_BATCH_TOOLS_SCHEMA: usize = 10;
/// Maximum number of tools allowed for `tool="all"` (unscoped or within a single domain).
pub const MAX_ALL_SCHEMA_TOOLS: usize = 25;
/// Maximum number of domain names listed inline inside error messages.
const MAX_ERROR_DOMAINS_SHOWN: usize = 20;

#[derive(Debug, Clone)]
pub struct ToolDomainGroup<'a> {
    pub domain: String,
    pub tools: Vec<&'a McpToolInfo>,
    pub read_count: usize,
    pub write_count: usize,
    pub destructive_count: usize,
}

/// Normalize a raw connector-declared domain identifier into a lowercase `[a-z0-9_]` slug (`1..=32` bytes).
pub fn normalize_domain_id(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(32));
    let mut last_sep = true;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_sep = false;
        } else if !last_sep {
            out.push('_');
            last_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() || out.len() > 32 {
        return None;
    }
    Some(out)
}

/// Extract an explicit domain identifier declared by the connector in MCP tool `annotations`
/// (`yiDomain` -> `domain` -> `category`).
pub fn extract_explicit_domain(annotations: &Value) -> Option<String> {
    let obj = annotations.as_object()?;
    for key in ["yiDomain", "domain", "category"] {
        if let Some(raw) = obj.get(key).and_then(Value::as_str) {
            if let Some(norm) = normalize_domain_id(raw) {
                return Some(norm);
            }
        }
    }
    None
}

/// Partition a server's tools strictly by connector-declared domains.
///
/// Returns `None` when no tool declares an explicit domain (avoiding fabricated domains).
/// When at least one tool declares a domain, every declared domain is preserved as-is and any
/// unannotated tools on the same server are grouped under `other`.
pub fn partition_tools<'a>(tools: &'a [McpToolInfo]) -> Option<Vec<ToolDomainGroup<'a>>> {
    let mut any_explicit = false;
    let mut buckets: BTreeMap<String, Vec<&'a McpToolInfo>> = BTreeMap::new();

    for tool in tools {
        let dom = match extract_explicit_domain(&tool.annotations) {
            Some(d) => {
                if d != OTHER_DOMAIN {
                    any_explicit = true;
                }
                d
            }
            None => OTHER_DOMAIN.to_string(),
        };
        buckets.entry(dom).or_default().push(tool);
    }

    if !any_explicit {
        return None;
    }

    let mut groups: Vec<ToolDomainGroup<'a>> = buckets
        .into_iter()
        .map(|(domain, list)| build_group(domain, list))
        .collect();

    groups.sort_by(|a, b| {
        let a_other = a.domain == OTHER_DOMAIN;
        let b_other = b.domain == OTHER_DOMAIN;
        a_other
            .cmp(&b_other)
            .then_with(|| b.tools.len().cmp(&a.tools.len()))
            .then_with(|| a.domain.cmp(&b.domain))
    });

    Some(groups)
}

fn build_group<'a>(domain: String, tools: Vec<&'a McpToolInfo>) -> ToolDomainGroup<'a> {
    let mut read_count = 0usize;
    let mut write_count = 0usize;
    let mut destructive_count = 0usize;
    for t in &tools {
        match t.risk.as_str() {
            "read" => read_count += 1,
            "destructive" => destructive_count += 1,
            _ => write_count += 1,
        }
    }
    ToolDomainGroup {
        domain,
        tools,
        read_count,
        write_count,
        destructive_count,
    }
}

/// Build a `tool_name -> domain` map from already-partitioned domain groups.
pub fn domain_map_from_groups(groups: &[ToolDomainGroup<'_>]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for g in groups {
        for t in &g.tools {
            map.insert(t.name.clone(), g.domain.clone());
        }
    }
    map
}

/// Map each tool name to its connector-declared domain (empty map if the server declares no domains).
pub fn resolved_domain_map(tools: &[McpToolInfo]) -> HashMap<String, String> {
    match partition_tools(tools) {
        Some(groups) => domain_map_from_groups(&groups),
        None => HashMap::new(),
    }
}

/// Resolve a caller-provided `domain` string against connector-declared domain groups
/// (case-insensitive, normalizing hyphens/spaces to underscores).
pub fn find_domain_group<'a, 'b>(
    groups: &'b [ToolDomainGroup<'a>],
    query_domain: &str,
) -> Option<&'b ToolDomainGroup<'a>> {
    let norm = normalize_domain_id(query_domain)?;
    groups.iter().find(|g| g.domain == norm)
}

/// Format a bounded comma-separated domain list for self-correcting error messages.
pub fn format_available_domains_hint(groups: &[ToolDomainGroup<'_>]) -> String {
    if groups.is_empty() {
        return "(none)".to_string();
    }
    let shown: Vec<&str> = groups
        .iter()
        .take(MAX_ERROR_DOMAINS_SHOWN)
        .map(|g| g.domain.as_str())
        .collect();
    if groups.len() > MAX_ERROR_DOMAINS_SHOWN {
        format!("{}, +{} more", shown.join(", "), groups.len() - MAX_ERROR_DOMAINS_SHOWN)
    } else {
        shown.join(", ")
    }
}

/// Split a search query into lowercase non-empty tokens (splitting on whitespace and hyphens so
/// `"merge-request"` and `"merge request"` both match `create_merge_request` / `merge_request`).
pub fn query_tokens(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || c == '-')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn matches_query(tool: &McpToolInfo, domain: Option<&str>, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let name_l = tool.name.to_ascii_lowercase();
    let desc_l = tool.description.to_ascii_lowercase();
    let dom_l = domain.map(|d| d.to_ascii_lowercase());
    tokens.iter().all(|tok| {
        name_l.contains(tok)
            || desc_l.contains(tok)
            || dom_l.as_ref().is_some_and(|d| d.contains(tok))
    })
}

fn format_risk_summary(g: &ToolDomainGroup<'_>) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if g.read_count > 0 {
        parts.push(format!("{}r", g.read_count));
    }
    if g.write_count > 0 {
        parts.push(format!("{}w", g.write_count));
    }
    if g.destructive_count > 0 {
        parts.push(format!("{}d", g.destructive_count));
    }
    if parts.is_empty() {
        "0".to_string()
    } else {
        parts.join("/")
    }
}

fn format_group_line(prefix: &str, tools: &[&McpToolInfo], shown: usize) -> String {
    let total = tools.len();
    if shown == 0 {
        return format!("{prefix}+{total} tools\n");
    }
    let capped = shown.min(total);
    let mut line = String::from(prefix);
    for (idx, t) in tools.iter().take(capped).enumerate() {
        if idx > 0 {
            line.push_str(", ");
        }
        line.push_str(&t.name);
    }
    if capped < total {
        line.push_str(&format!(", +{} more", total - capped));
    }
    line.push('\n');
    line
}

/// Render an L1 domain-grouped overview strictly bounded by `MAX_L1_DIRECTORY_BYTES` (`< 3584` bytes).
/// Uses round-robin water-filling so small domains keep all tool names and large domains gracefully
/// show representative tools + `+N more` without ever overflowing the budget.
pub fn render_domain_overview(
    server_name: &str,
    total_tools: usize,
    groups: &[ToolDomainGroup<'_>],
) -> String {
    let domain_word = if groups.len() == 1 { "domain" } else { "domains" };
    let header = format!(
        "MCP server `{server_name}` ({total_tools} tools across {} {domain_word}):\n",
        groups.len(),
    );

    let mut example_domains: Vec<&str> = groups
        .iter()
        .filter(|g| g.domain != OTHER_DOMAIN)
        .take(6)
        .map(|g| g.domain.as_str())
        .collect();
    if example_domains.is_empty() {
        example_domains = groups.iter().take(6).map(|g| g.domain.as_str()).collect();
    }
    let domain_hint = if example_domains.is_empty() {
        "<domain>".to_string()
    } else {
        format!("<{}>", example_domains.join("|"))
    };
    let footer = format!(
        "Next: mcp_guide(server=\"{server_name}\", domain=\"{domain_hint}\") for descriptions, \
         mcp_guide(server=\"{server_name}\", query=\"<keywords>\") to search, \
         or mcp_guide(server=\"{server_name}\", tool=\"<name>\") / tools=[...] for full inputSchema."
    );

    let body_budget = MAX_L1_DIRECTORY_BYTES.saturating_sub(header.len() + footer.len());

    let prefixes: Vec<String> = groups
        .iter()
        .map(|g| format!("- `{}` ({}; {}): ", g.domain, g.tools.len(), format_risk_summary(g)))
        .collect();
    let min_lens: Vec<usize> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| format_group_line(&prefixes[i], &g.tools, 0).len())
        .collect();

    let mut visible = groups.len();
    loop {
        let omitted = groups.len() - visible;
        let omitted_len = if omitted > 0 {
            format!("... +{omitted} more domains (use query=\"<keywords>\")\n").len()
        } else {
            0
        };
        let base_sum: usize = min_lens.iter().take(visible).sum::<usize>() + omitted_len;
        if base_sum <= body_budget || visible == 0 {
            break;
        }
        visible -= 1;
    }

    let omitted = groups.len() - visible;
    let omitted_line = if omitted > 0 {
        format!("... +{omitted} more domains (use query=\"<keywords>\")\n")
    } else {
        String::new()
    };

    let mut shown = vec![0usize; visible];
    let mut line_lens: Vec<usize> = min_lens.iter().take(visible).copied().collect();
    let mut used: usize = line_lens.iter().sum::<usize>() + omitted_line.len();

    loop {
        let mut progressed = false;
        for i in 0..visible {
            if shown[i] < groups[i].tools.len() {
                let next_len = format_group_line(&prefixes[i], &groups[i].tools, shown[i] + 1).len();
                let next_used = used.saturating_sub(line_lens[i]) + next_len;
                if next_used <= body_budget {
                    shown[i] += 1;
                    line_lens[i] = next_len;
                    used = next_used;
                    progressed = true;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    let mut out = String::with_capacity((header.len() + used + footer.len()).min(MAX_L1_DIRECTORY_BYTES + 64));
    out.push_str(&header);
    for i in 0..visible {
        out.push_str(&format_group_line(&prefixes[i], &groups[i].tools, shown[i]));
    }
    if !omitted_line.is_empty() {
        out.push_str(&omitted_line);
    }
    out.push_str(&footer);
    out
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        return String::new();
    }
    let limit = max_bytes - 3;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    format!("{}...", s[..end].trim_end())
}

/// Render a flat compact L1 directory strictly bounded by `MAX_L1_DIRECTORY_BYTES` (`< 3584` bytes)
/// for large (`> 15` tools) servers whose connector declared no tool domains.
pub fn render_flat_compact_directory(server_name: &str, tools: &[McpToolInfo]) -> String {
    let header = format!(
        "MCP server `{server_name}` ({} tools):\n",
        tools.len(),
    );
    let footer = format!(
        "Next: mcp_guide(server=\"{server_name}\", query=\"<keywords>\") to search, \
         or mcp_guide(server=\"{server_name}\", tool=\"<name>\") / tools=[...] for full inputSchema."
    );
    let body_budget = MAX_L1_DIRECTORY_BYTES.saturating_sub(header.len() + footer.len());

    let name_only_lens: Vec<usize> = tools
        .iter()
        .map(|t| 2 + t.name.len() + 2 + t.risk.len() + 2) // "- {name} [{risk}]\n"
        .collect();
    let total_name_only: usize = name_only_lens.iter().sum();

    let mut out = String::with_capacity(MAX_L1_DIRECTORY_BYTES.min(3580));
    out.push_str(&header);

    if total_name_only <= body_budget && !tools.is_empty() {
        // All tool names fit; spend leftover budget evenly on short single-line descriptions.
        // Adding ": " costs 2 extra bytes per line that gets a description.
        let leftover = body_budget.saturating_sub(total_name_only);
        let per_desc_max = (leftover / tools.len()).saturating_sub(2).min(48);
        for t in tools {
            let first_line = t.description.lines().next().unwrap_or("").trim();
            if per_desc_max >= 8 && !first_line.is_empty() {
                let short = truncate_utf8_bytes(first_line, per_desc_max);
                out.push_str(&format!("- {} [{}]: {}\n", t.name, t.risk, short));
            } else {
                out.push_str(&format!("- {} [{}]\n", t.name, t.risk));
            }
        }
    } else {
        // Even name-only lines exceed budget: emit as many lines as fit + omitted summary.
        let mut visible = tools.len();
        loop {
            let omitted = tools.len() - visible;
            let omitted_len = if omitted > 0 {
                format!("... +{omitted} more tools (use query=\"<keywords>\")\n").len()
            } else {
                0
            };
            let sum: usize = name_only_lens.iter().take(visible).sum::<usize>() + omitted_len;
            if sum <= body_budget || visible == 0 {
                break;
            }
            visible -= 1;
        }
        for t in tools.iter().take(visible) {
            out.push_str(&format!("- {} [{}]\n", t.name, t.risk));
        }
        if visible < tools.len() {
            out.push_str(&format!(
                "... +{} more tools (use query=\"<keywords>\")\n",
                tools.len() - visible
            ));
        }
    }

    out.push_str(&footer);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mk_tool(name: &str, risk: &str, domain: Option<&str>) -> McpToolInfo {
        let annotations = match domain {
            Some(d) => json!({ "yiDomain": d }),
            None => json!({}),
        };
        McpToolInfo {
            name: name.to_string(),
            description: format!("Description for {name}"),
            input_schema: json!({ "type": "object", "properties": {} }),
            annotations,
            risk: risk.to_string(),
        }
    }

    #[test]
    fn explicit_domains_partition_cleanly_and_preserve_singletons() {
        let tools = vec![
            mk_tool("app_custom_a", "read", Some("OAuth")),
            mk_tool("app_custom_b", "write", Some("billing-plan")),
            mk_tool("app_item_1", "read", Some("item")),
            mk_tool("app_item_2", "write", Some("item")),
            mk_tool("app_misc", "read", None),
        ];
        let groups = partition_tools(&tools).expect("declared domains should partition");
        let names: Vec<&str> = groups.iter().map(|g| g.domain.as_str()).collect();
        assert_eq!(names, vec!["item", "billing_plan", "oauth", "other"]);
    }

    #[test]
    fn unannotated_server_returns_none_without_fabricating_domains() {
        let tools = vec![
            mk_tool("create_merge_request", "write", None),
            mk_tool("get_merge_request", "read", None),
            mk_tool("list_issues", "read", None),
        ];
        assert!(partition_tools(&tools).is_none());
        assert!(resolved_domain_map(&tools).is_empty());
    }

    #[test]
    fn domain_lookup_normalizes_hyphens_and_case() {
        let tools = vec![
            mk_tool("t1", "write", Some("merge_request")),
            mk_tool("t2", "read", Some("issue")),
        ];
        let groups = partition_tools(&tools).unwrap();
        assert_eq!(find_domain_group(&groups, "Merge-Request").unwrap().domain, "merge_request");
        assert_eq!(find_domain_group(&groups, "ISSUE").unwrap().domain, "issue");
        assert!(find_domain_group(&groups, "unknown").is_none());
    }

    #[test]
    fn multi_keyword_and_hyphen_query_matching() {
        let t = mk_tool("create_merge_request", "write", Some("merge_request"));
        assert!(matches_query(&t, Some("merge_request"), &query_tokens("merge request")));
        assert!(matches_query(&t, Some("merge_request"), &query_tokens("merge-request")));
        assert!(!matches_query(&t, Some("merge_request"), &query_tokens("merge pipeline")));
    }

    #[test]
    fn render_domain_overview_stays_strictly_under_3584_bytes_for_300_tools() {
        let mut tools = Vec::new();
        for d in 0..20 {
            for k in 0..15 {
                let risk = match k % 5 {
                    0 => "destructive",
                    1 | 2 => "write",
                    _ => "read",
                };
                tools.push(mk_tool(
                    &format!("srv_action_domain{d:02}_operation_item_{k:02}"),
                    risk,
                    Some(&format!("domain_{d:02}")),
                ));
            }
        }
        let groups = partition_tools(&tools).unwrap();
        let rendered = render_domain_overview("mega_server", tools.len(), &groups);
        assert!(
            rendered.len() <= MAX_L1_DIRECTORY_BYTES && rendered.len() < 3584,
            "300-tool overview must stay strictly < 3584 bytes, got {}",
            rendered.len()
        );
        assert!(rendered.contains("300 tools across 20 domains"));
        assert!(rendered.contains("domain_00"));
        assert!(rendered.contains("domain_19"));
        assert!(rendered.contains("more"));
    }

    #[test]
    fn render_domain_overview_handles_200_distinct_domains_under_budget() {
        let mut tools = Vec::new();
        for d in 0..200 {
            tools.push(mk_tool(&format!("t_{d:03}"), "read", Some(&format!("dom_{d:03}"))));
        }
        let groups = partition_tools(&tools).unwrap();
        let rendered = render_domain_overview("wide_server", tools.len(), &groups);
        assert!(
            rendered.len() <= MAX_L1_DIRECTORY_BYTES && rendered.len() < 3584,
            "200-domain overview must stay strictly < 3584 bytes, got {}",
            rendered.len()
        );
        assert!(rendered.contains("more domains"));
        let hint = format_available_domains_hint(&groups);
        assert!(hint.contains("+180 more"));
    }

    #[test]
    fn render_flat_compact_directory_stays_under_budget_for_200_unannotated_tools() {
        let tools: Vec<McpToolInfo> = (0..200)
            .map(|i| mk_tool(&format!("unannotated_tool_operation_{i:03}"), "read", None))
            .collect();
        let rendered = render_flat_compact_directory("raw_srv", &tools);
        assert!(
            rendered.len() <= MAX_L1_DIRECTORY_BYTES && rendered.len() < 3584,
            "200-tool flat directory must stay strictly < 3584 bytes, got {}",
            rendered.len()
        );
        assert!(rendered.contains("more tools"));
    }
}
