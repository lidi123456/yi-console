//! Lightweight local `SKILL.md` scanner and command classifier shared across AI tool adapters.
//!
//! Used for:
//! - Discovering Kiro skills (`.kiro/skills/*/SKILL.md`, which `kiro-cli acp` omits from `_kiro.dev/commands/available`).
//! - Classifying ACP/Claude command entries into `"skill"` vs `"command"` when the protocol lacks `_meta`.
//! - Zero-latency cold-session skill listing when a tool process has not started yet.
//! - Recognizing `/<skill>` turns in `hub/deliver.rs` so skills keep checkpoints and Bot routing.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use yi_proto::{AgentId, SlashCommand};

/// Max bytes read from a single `SKILL.md` frontmatter file (prevents scanning huge files).
const MAX_SKILL_READ_BYTES: u64 = 64 * 1024;
/// Max directory levels walked upward while searching for `.git`.
const MAX_ANCESTOR_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSkill {
    pub name: String,
    pub description: String,
    pub scope: &'static str,
    pub path: PathBuf,
}

fn unquote_yaml(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 {
        if s.starts_with('"') && s.ends_with('"') {
            return s[1..s.len() - 1]
                .replace(r#"\""#, "\"")
                .replace(r"\\", r"\");
        }
        if s.starts_with('\'') && s.ends_with('\'') {
            return s[1..s.len() - 1].replace("''", "'");
        }
    }
    s.to_string()
}

fn is_block_scalar_header(val: &str) -> bool {
    let t = val.trim();
    if let Some(first) = t.chars().next() {
        if first == '>' || first == '|' {
            return t[1..].chars().all(|c| matches!(c, '-' | '+' | '0'..='9'));
        }
    }
    false
}

/// Parse YAML frontmatter from `SKILL.md`, returning `(name, description)`.
/// Returns `None` when `user-invocable` / `user_invocable` is explicitly `false` or no valid name exists.
pub(crate) fn parse_skill_md(content: &str, fallback_dir_name: &str) -> Option<(String, String)> {
    let normalized = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut name = String::new();
    let mut description = String::new();
    let mut short_desc = String::new();
    let mut user_invocable = true;

    if lines.first().is_some_and(|l| l.trim() == "---") {
        let end_idx = lines
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, l)| matches!(l.trim(), "---" | "..."))
            .map(|(i, _)| i)
            .unwrap_or(lines.len());

        let fm = &lines[1..end_idx];
        let mut i = 0;
        while i < fm.len() {
            let line = fm[i];
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t']) {
                i += 1;
                continue;
            }
            let Some((raw_k, raw_v)) = line.split_once(':') else {
                i += 1;
                continue;
            };
            let key = raw_k.trim().to_ascii_lowercase();
            let val_trimmed = raw_v.trim();

            let value = if is_block_scalar_header(val_trimmed) {
                let mut parts = Vec::new();
                i += 1;
                while i < fm.len() {
                    let sub = fm[i];
                    if sub.trim().is_empty() {
                        i += 1;
                        continue;
                    }
                    if !sub.starts_with([' ', '\t']) {
                        break;
                    }
                    parts.push(sub.trim());
                    i += 1;
                }
                parts.join(" ")
            } else {
                i += 1;
                unquote_yaml(val_trimmed)
            };

            match key.as_str() {
                "name" => name = value.trim().trim_start_matches('/').to_string(),
                "description" => description = value,
                "short-description" | "short_description" => short_desc = value,
                "user-invocable" | "user_invocable" => {
                    if value.trim().eq_ignore_ascii_case("false") {
                        user_invocable = false;
                    }
                }
                _ => {}
            }
        }
    }

    if !user_invocable {
        return None;
    }

    if name.is_empty() {
        name = fallback_dir_name.trim().trim_start_matches('/').to_string();
    }
    if name.is_empty() {
        return None;
    }

    let raw_desc = if description.trim().is_empty() {
        short_desc
    } else {
        description
    };
    let collapsed = raw_desc.split_whitespace().collect::<Vec<_>>().join(" ");
    let final_desc = crate::util::truncate(&collapsed, 200);
    Some((name, final_desc))
}

fn norm_path_cmp(p: &Path) -> String {
    let can = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = can
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .map(|rest| rest.to_string())
        .unwrap_or_else(|| can.to_string_lossy().to_string())
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    s
}

/// Walk from `cwd` upward up to and including the nearest `.git` root (capped at 16 levels).
/// When no `.git` exists in ancestors, returns only `[cwd]` to avoid scanning unrelated user/system dirs.
pub(crate) fn repo_ancestors(cwd: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut cur = Some(cwd.to_path_buf());
    let mut found_git = false;
    while let Some(dir) = cur {
        let has_git = dir.join(".git").exists();
        chain.push(dir.clone());
        if has_git {
            found_git = true;
            break;
        }
        if chain.len() >= MAX_ANCESTOR_DEPTH {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    if found_git {
        chain
    } else {
        vec![cwd.to_path_buf()]
    }
}

/// Like [`repo_ancestors`], excluding `host_home` so user-global directories under `$HOME`
/// are never misclassified as repo-local when a session's `cwd` is the home directory.
pub(crate) fn repo_ancestors_excluding_home(cwd: &Path, host_home: &Path) -> Vec<PathBuf> {
    let home_norm = norm_path_cmp(host_home);
    repo_ancestors(cwd)
        .into_iter()
        .filter(|a| norm_path_cmp(a) != home_norm)
        .collect()
}

fn read_skill_file(path: &Path) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_SKILL_READ_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn scan_skills_dir(
    dir: &Path,
    scope: &'static str,
    out: &mut Vec<LocalSkill>,
    seen: &mut HashSet<String>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let fname = e.file_name().to_string_lossy().into_owned();
            if fname.starts_with('.') {
                return None;
            }
            Some((fname, e.path()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (dir_name, entry_path) in entries {
        if !entry_path.is_dir() {
            continue;
        }
        let skill_path = {
            let upper = entry_path.join("SKILL.md");
            if upper.is_file() {
                upper
            } else {
                let lower = entry_path.join("skill.md");
                if lower.is_file() {
                    lower
                } else {
                    continue;
                }
            }
        };
        let Some(content) = read_skill_file(&skill_path) else {
            continue;
        };
        let Some((name, description)) = parse_skill_md(&content, &dir_name) else {
            continue;
        };
        let key = name.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        out.push(LocalSkill {
            name,
            description,
            scope,
            path: skill_path,
        });
    }
}

/// Generic local `SKILL.md` scanner parameterized by an agent's repo-relative and user skill directories.
pub(crate) fn scan_skill_dirs(
    repo_rels: &[&str],
    user_dirs: &[PathBuf],
    cwd: &Path,
    host_home: &Path,
) -> Vec<LocalSkill> {
    let ancestors = repo_ancestors_excluding_home(cwd, host_home);

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for anc in &ancestors {
        for rel in repo_rels {
            scan_skills_dir(&anc.join(rel), "repo", &mut out, &mut seen);
        }
    }

    for dir in user_dirs {
        scan_skills_dir(dir, "user", &mut out, &mut seen);
    }

    out
}

/// Generic command classifier matching against discovered `LocalSkill`s plus optional agent-specific rules.
pub(crate) fn classify_commands_with_skills(
    cmds: &mut [SlashCommand],
    local_skills: &[LocalSkill],
    extra_classifier: Option<fn(&SlashCommand) -> Option<&'static str>>,
) {
    if cmds.is_empty() {
        return;
    }
    let local_map: HashMap<String, &'static str> = local_skills
        .iter()
        .map(|s| (s.name.to_ascii_lowercase(), s.scope))
        .collect();

    for cmd in cmds.iter_mut() {
        if cmd.kind.is_some() {
            continue;
        }
        let key = cmd.name.to_ascii_lowercase();
        if let Some(&sc) = local_map.get(&key) {
            cmd.kind = Some("skill".into());
            cmd.scope = Some(sc.into());
            continue;
        }
        if let Some(f) = extra_classifier {
            if let Some(sc) = f(cmd) {
                cmd.kind = Some("skill".into());
                cmd.scope = Some(sc.into());
            }
        }
    }
}

fn resolve_skills_agent(agent: &AgentId) -> Option<std::sync::Arc<dyn crate::agents::AiAgent>> {
    if let Some(slug) = agent.custom_acp_slug() {
        return crate::agents::custom_acp::CustomAcpAgent::try_new(
            yi_proto::AcpAgentConfig {
                id: slug.to_string(),
                name: slug.to_string(),
                command: String::new(),
                args: vec![],
                env: Default::default(),
                auth_method: None,
                login_hint: None,
                color: None,
                enabled: true,
                pass_mcp_servers: true,
                bypass_args: vec![],
                bypass_env: Default::default(),
            },
        )
        .map(|a| std::sync::Arc::new(a) as std::sync::Arc<dyn crate::agents::AiAgent>);
    }
    static BUILTIN_REG: std::sync::OnceLock<crate::agents::AgentRegistry> =
        std::sync::OnceLock::new();
    let reg = BUILTIN_REG.get_or_init(|| crate::agents::AgentRegistry::new(false));
    let settings = yi_proto::DaemonSettings::default();
    reg.resolve(agent, &settings)
}

/// Discover local `SKILL.md` skills for `agent` by delegating to the agent's `AgentSkills` driver.
pub(crate) fn scan_tool_skills_with_home(
    agent: &AgentId,
    cwd: &Path,
    config_dir: Option<&Path>,
    host_home: &Path,
) -> Vec<LocalSkill> {
    resolve_skills_agent(agent)
        .and_then(|a| a.skills().map(|s| s.scan_local_skills(cwd, config_dir, host_home)))
        .unwrap_or_default()
}

/// Resolve user-scope skill directories for `agent` by delegating to the agent's `AgentSkills` driver.
#[allow(dead_code)]
pub(crate) fn user_skill_dirs_for(
    agent: &AgentId,
    config_dir: Option<&Path>,
    host_home: &Path,
) -> Vec<PathBuf> {
    resolve_skills_agent(agent)
        .and_then(|a| a.skills().map(|s| s.user_skill_dirs(config_dir, host_home)))
        .unwrap_or_default()
}

/// Convert local `SKILL.md` entries into `SlashCommand` items with `kind: "skill"`.
pub fn to_slash_commands(skills: &[LocalSkill]) -> Vec<SlashCommand> {
    skills
        .iter()
        .map(|s| SlashCommand {
            name: s.name.clone(),
            description: s.description.clone(),
            hint: String::new(),
            kind: Some("skill".into()),
            display_name: None,
            scope: Some(s.scope.into()),
        })
        .collect()
}

/// Filter a slash command list down to agent-wide cacheable built-in entries safe to persist across
/// restarts and repositories:
/// - Keeps non-skill built-in commands except project-scoped entries (`scope == "repo"`) and
///   dynamic MCP prompts (`mcp__*`).
/// - Keeps bundled/system skills (`kind == "skill"` and `scope == "system"`), which are not
///   present in user/repo `SKILL.md` directories.
/// - Drops `repo` / `user` / unscoped skills so cold sessions always scan live local `SKILL.md`
///   files for the current workspace and account without cross-repo leakage.
pub(crate) fn filter_cacheable_builtin_commands(cmds: &[SlashCommand]) -> Vec<SlashCommand> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for c in cmds {
        let name = c.name.trim().trim_start_matches('/');
        if name.is_empty() {
            continue;
        }
        let low = name.to_ascii_lowercase();
        if low.starts_with("mcp__") {
            continue;
        }
        if c.scope.as_deref() == Some("repo") {
            continue;
        }
        if c.kind.as_deref() == Some("skill") && c.scope.as_deref() != Some("system") {
            continue;
        }
        if !seen.insert(low) {
            continue;
        }
        let mut item = c.clone();
        item.name = name.to_string();
        out.push(item);
    }
    out
}

/// Merge persisted/default built-in commands with live workspace/user `LocalSkill` entries for cold
/// sessions. If a local `SKILL.md` shares a name with a cached entry, the local skill takes
/// precedence so `kind: "skill"` and `scope` stay consistent with `Hub::is_skill_invocation`.
pub(crate) fn merge_cold_commands(
    cached_or_defaults: Vec<SlashCommand>,
    local_skills: &[LocalSkill],
) -> Vec<SlashCommand> {
    let local_cmds = to_slash_commands(local_skills);
    if cached_or_defaults.is_empty() {
        return local_cmds;
    }
    if local_cmds.is_empty() {
        return cached_or_defaults;
    }
    let mut local_by_name: HashMap<String, SlashCommand> = HashMap::new();
    let mut local_order: Vec<String> = Vec::with_capacity(local_cmds.len());
    for sc in local_cmds {
        let k = sc.name.to_ascii_lowercase();
        if !local_by_name.contains_key(&k) {
            local_order.push(k.clone());
            local_by_name.insert(k, sc);
        }
    }
    let mut out = Vec::with_capacity(cached_or_defaults.len() + local_order.len());
    let mut seen: HashSet<String> = HashSet::new();
    for c in cached_or_defaults {
        let k = c.name.to_ascii_lowercase();
        if !seen.insert(k.clone()) {
            continue;
        }
        if let Some(local_sc) = local_by_name.remove(&k) {
            out.push(local_sc);
        } else {
            out.push(c);
        }
    }
    for k in local_order {
        if let Some(local_sc) = local_by_name.remove(&k) {
            out.push(local_sc);
        }
    }
    out
}

/// Classify protocol-reported `SlashCommand` entries, setting `kind: Some("skill")` and `scope`
/// when matched by protocol tags or local `SKILL.md` discovery.
pub fn classify_commands(
    agent: &AgentId,
    cmds: &mut [SlashCommand],
    cwd: &Path,
    config_dir: Option<&Path>,
) {
    classify_commands_with_home(agent, cmds, cwd, config_dir, &crate::paths::home());
}

pub(crate) fn classify_commands_with_home(
    agent: &AgentId,
    cmds: &mut [SlashCommand],
    cwd: &Path,
    config_dir: Option<&Path>,
    host_home: &Path,
) {
    if cmds.is_empty() {
        return;
    }
    if let Some(agent) = resolve_skills_agent(agent) {
        if let Some(skills) = agent.skills() {
            skills.classify_commands(cmds, cwd, config_dir, host_home);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_skill(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn parse_skill_md_handles_yaml_variants_and_opt_out() {
        let folded = "\u{feff}---\r\nname: \"agy-customizations\"\r\ndescription: >-\r\n  First line\r\n  second line with \"quotes\"\r\n---\r\nBody";
        let (n, d) = parse_skill_md(folded, "fallback").unwrap();
        assert_eq!(n, "agy-customizations");
        assert_eq!(d, "First line second line with \"quotes\"");

        let quoted = "---\nname: '/custom'\nshort-description: 'Single ''quoted'' desc'\n---\n";
        let (n2, d2) = parse_skill_md(quoted, "fallback").unwrap();
        assert_eq!(n2, "custom");
        assert_eq!(d2, "Single 'quoted' desc");

        let no_fm = "# Just markdown";
        let (n3, d3) = parse_skill_md(no_fm, "my-dir").unwrap();
        assert_eq!(n3, "my-dir");
        assert_eq!(d3, "");

        let hidden = "---\nname: internal\nuser-invocable: False\ndescription: hidden\n---\n";
        assert!(parse_skill_md(hidden, "internal").is_none());
    }

    #[test]
    fn scans_repo_ancestors_dedupes_repo_over_user_and_skips_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        let sub = repo.join("packages/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        mk_skill(&sub, ".kiro/skills/sub-skill/SKILL.md", "---\nname: sub-skill\ndescription: Sub\n---\n");
        mk_skill(&repo, ".kiro/skills/shared/SKILL.md", "---\nname: shared\ndescription: Repo copy\n---\n");
        mk_skill(&host, ".kiro/skills/shared/SKILL.md", "---\nname: shared\ndescription: User copy\n---\n");
        mk_skill(&host, ".kiro/skills/user-only/SKILL.md", "---\nname: user-only\ndescription: User only\n---\n");
        mk_skill(&host, ".kiro/skills/.hidden/SKILL.md", "---\nname: hidden\ndescription: Ignored\n---\n");

        let found = scan_tool_skills_with_home(&AgentId::builtin("kiro"), &sub, None, &host);
        let names: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|s| (s.name.as_str(), s.scope, s.description.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("sub-skill", "repo", "Sub"),
                ("shared", "repo", "Repo copy"),
                ("user-only", "user", "User only"),
            ]
        );
    }

    #[test]
    fn classify_commands_tags_cursor_local_and_agy_builtin_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        mk_skill(&repo, ".claude/skills/deploy/SKILL.md", "---\nname: deploy\ndescription: Deploy\n---\n");
        mk_skill(&host, ".qoder/skills/review-pr/SKILL.md", "---\nname: review-pr\ndescription: Review\n---\n");
        mk_skill(&host, ".gemini/config/skills/windows-remote/SKILL.md", "---\nname: windows-remote\ndescription: Win\n---\n");

        let mut claude_cmds = vec![
            SlashCommand { name: "compact".into(), description: "Compact".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "deploy".into(), description: "Deploy (project)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(&AgentId::builtin("claude"), &mut claude_cmds, &repo, None, &host);
        assert_eq!(claude_cmds[0].kind, None);
        assert_eq!(claude_cmds[1].kind.as_deref(), Some("skill"));
        assert_eq!(claude_cmds[1].scope.as_deref(), Some("repo"));

        let mut cursor_cmds = vec![
            SlashCommand { name: "simplify".into(), description: "Simplify (global)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "create-rule".into(), description: "Rules (builtin skill)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "my-cur".into(), description: "Custom (project skill)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "u-cur".into(), description: "User (user skill)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(&AgentId::builtin("cursor"), &mut cursor_cmds, &repo, None, &host);
        assert_eq!(cursor_cmds[0].kind, None);
        assert_eq!((cursor_cmds[1].kind.as_deref(), cursor_cmds[1].scope.as_deref()), (Some("skill"), Some("system")));
        assert_eq!((cursor_cmds[2].kind.as_deref(), cursor_cmds[2].scope.as_deref()), (Some("skill"), Some("repo")));
        assert_eq!((cursor_cmds[3].kind.as_deref(), cursor_cmds[3].scope.as_deref()), (Some("skill"), Some("user")));

        let mut agy_cmds = vec![
            SlashCommand { name: "compact".into(), description: "Compact".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "swarm".into(), description: "Swarm".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "windows-remote".into(), description: "Win".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(&AgentId::builtin("antigravity"), &mut agy_cmds, &repo, None, &host);
        assert_eq!(agy_cmds[0].kind, None);
        assert_eq!((agy_cmds[1].kind.as_deref(), agy_cmds[1].scope.as_deref()), (Some("skill"), Some("system")));
        assert_eq!((agy_cmds[2].kind.as_deref(), agy_cmds[2].scope.as_deref()), (Some("skill"), Some("user")));

        let mut qoder_cmds = vec![
            SlashCommand { name: "review-pr".into(), description: "Review".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(&AgentId::builtin("qoder"), &mut qoder_cmds, &repo, None, &host);
        assert_eq!((qoder_cmds[0].kind.as_deref(), qoder_cmds[0].scope.as_deref()), (Some("skill"), Some("user")));
    }

    #[test]
    fn filter_and_merge_cold_commands_prevent_cross_repo_leaks_and_keep_system_skills() {
        let mk = |name: &str, kind: Option<&str>, scope: Option<&str>| SlashCommand {
            name: name.into(),
            description: format!("Desc {name}"),
            hint: String::new(),
            kind: kind.map(str::to_string),
            display_name: None,
            scope: scope.map(str::to_string),
        };
        let raw = vec![
            mk("/plan", None, None),
            mk("PLAN", None, None), // duplicate case-insensitive
            mk("bundled-guide", Some("skill"), Some("system")),
            mk("repo-only-skill", Some("skill"), Some("repo")),
            mk("user-only-skill", Some("skill"), Some("user")),
            mk("unscoped-skill", Some("skill"), None),
            mk("repo-prompt", None, Some("repo")),
            mk("mcp__github__search", None, None),
            mk("MCP__slack__post", None, None),
        ];
        let filtered = filter_cacheable_builtin_commands(&raw);
        let names: Vec<(&str, Option<&str>, Option<&str>)> = filtered
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("plan", None, None),
                ("bundled-guide", Some("skill"), Some("system")),
            ]
        );

        let local = vec![
            LocalSkill {
                name: "plan".into(), // collides with cached built-in -> local skill wins
                description: "Local plan skill".into(),
                scope: "repo",
                path: PathBuf::from("/repo/.agents/skills/plan/SKILL.md"),
            },
            LocalSkill {
                name: "deploy".into(),
                description: "Deploy app".into(),
                scope: "repo",
                path: PathBuf::from("/repo/.agents/skills/deploy/SKILL.md"),
            },
        ];
        let merged = merge_cold_commands(filtered, &local);
        let merged_summary: Vec<(&str, Option<&str>, Option<&str>)> = merged
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_deref(), c.scope.as_deref()))
            .collect();
        assert_eq!(
            merged_summary,
            vec![
                ("plan", Some("skill"), Some("repo")),
                ("bundled-guide", Some("skill"), Some("system")),
                ("deploy", Some("skill"), Some("repo")),
            ]
        );
    }
}
