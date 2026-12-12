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
use yi_proto::{SlashCommand, ToolKind};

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

/// Discover local `SKILL.md` skills for `tool` across repo and user skill roots.
pub(crate) fn scan_tool_skills_with_home(
    tool: ToolKind,
    cwd: &Path,
    config_dir: Option<&Path>,
    host_home: &Path,
) -> Vec<LocalSkill> {
    let repo_rels: &[&str] = match tool {
        ToolKind::Kiro => &[".kiro/skills"],
        ToolKind::Claude => &[".claude/skills"],
        ToolKind::Cursor => &[".cursor/skills", ".claude/skills", ".agents/skills"],
        ToolKind::Qoder => &[".qoder/skills", ".agents/skills"],
        ToolKind::Codebuddy => &[".codebuddy/skills", ".agents/skills"],
        ToolKind::Antigravity => &[".agents/skills", ".agent/skills"],
        ToolKind::Opencode => &[".opencode/skills", ".claude/skills", ".agents/skills"],
        ToolKind::Pi => &[".pi/skills", ".agents/skills"],
        ToolKind::Acp => &[".agents/skills"],
        ToolKind::Codex | ToolKind::Shell | ToolKind::Files | ToolKind::Browser => return vec![],
    };

    let home_norm = norm_path_cmp(host_home);
    let ancestors: Vec<PathBuf> = repo_ancestors(cwd)
        .into_iter()
        .filter(|a| norm_path_cmp(a) != home_norm)
        .collect();

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for anc in &ancestors {
        for rel in repo_rels {
            scan_skills_dir(&anc.join(rel), "repo", &mut out, &mut seen);
        }
    }

    let mut user_dirs: Vec<PathBuf> = Vec::new();
    match tool {
        ToolKind::Kiro => {
            user_dirs.push(host_home.join(".kiro").join("skills"));
        }
        ToolKind::Claude => {
            if let Some(cfg) = config_dir {
                user_dirs.push(cfg.join("skills"));
            }
            user_dirs.push(host_home.join(".claude").join("skills"));
        }
        ToolKind::Cursor => {
            user_dirs.push(host_home.join(".cursor").join("skills"));
            user_dirs.push(host_home.join(".claude").join("skills"));
            user_dirs.push(host_home.join(".agents").join("skills"));
        }
        ToolKind::Qoder => {
            if let Some(cfg) = config_dir {
                user_dirs.push(cfg.join("skills"));
            }
            user_dirs.push(host_home.join(".qoder").join("skills"));
            user_dirs.push(host_home.join(".agents").join("skills"));
        }
        ToolKind::Codebuddy => {
            user_dirs.push(host_home.join(".codebuddy").join("skills"));
            user_dirs.push(host_home.join(".agents").join("skills"));
        }
        ToolKind::Antigravity => {
            user_dirs.push(host_home.join(".gemini").join("config").join("skills"));
        }
        ToolKind::Opencode => {
            if let Ok(cfg) = std::env::var("OPENCODE_CONFIG_DIR") {
                if !cfg.trim().is_empty() {
                    user_dirs.push(PathBuf::from(cfg).join("skills"));
                }
            }
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
                if !xdg.trim().is_empty() {
                    user_dirs.push(PathBuf::from(xdg).join("opencode").join("skills"));
                }
            }
            user_dirs.push(host_home.join(".config").join("opencode").join("skills"));
            user_dirs.push(host_home.join(".agents").join("skills"));
        }
        ToolKind::Pi => {
            if let Ok(agent_dir) = std::env::var("PI_CODING_AGENT_DIR") {
                if !agent_dir.trim().is_empty() {
                    user_dirs.push(PathBuf::from(agent_dir).join("skills"));
                }
            }
            user_dirs.push(host_home.join(".pi").join("agent").join("skills"));
            user_dirs.push(host_home.join(".agents").join("skills"));
        }
        ToolKind::Acp => {
            user_dirs.push(host_home.join(".agents").join("skills"));
        }
        ToolKind::Codex | ToolKind::Shell | ToolKind::Files | ToolKind::Browser => {}
    }

    for dir in user_dirs {
        scan_skills_dir(&dir, "user", &mut out, &mut seen);
    }

    out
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

pub(crate) fn cursor_skill_scope(desc: &str) -> Option<&'static str> {
    let trimmed = desc.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("(project skill)") {
        Some("repo")
    } else if lower.ends_with("(user skill)") || lower.ends_with("(global skill)") {
        Some("user")
    } else if lower.ends_with("(builtin skill)") {
        Some("system")
    } else {
        None
    }
}

/// Classify protocol-reported `SlashCommand` entries, setting `kind: Some("skill")` and `scope`
/// when matched by protocol tags or local `SKILL.md` discovery.
pub fn classify_commands(
    tool: ToolKind,
    cmds: &mut [SlashCommand],
    cwd: &Path,
    config_dir: Option<&Path>,
) {
    classify_commands_with_home(tool, cmds, cwd, config_dir, &crate::paths::home());
}

pub(crate) fn classify_commands_with_home(
    tool: ToolKind,
    cmds: &mut [SlashCommand],
    cwd: &Path,
    config_dir: Option<&Path>,
    host_home: &Path,
) {
    if cmds.is_empty() || matches!(tool, ToolKind::Codex | ToolKind::Shell | ToolKind::Files | ToolKind::Browser) {
        return;
    }

    let local_skills = scan_tool_skills_with_home(tool, cwd, config_dir, host_home);
    let local_map: HashMap<String, &'static str> = local_skills
        .into_iter()
        .map(|s| (s.name.to_ascii_lowercase(), s.scope))
        .collect();

    for cmd in cmds.iter_mut() {
        if cmd.kind.is_some() {
            continue;
        }
        if tool == ToolKind::Cursor {
            if let Some(sc) = cursor_skill_scope(&cmd.description) {
                cmd.kind = Some("skill".into());
                cmd.scope = Some(sc.into());
                continue;
            }
        }
        let key = cmd.name.to_ascii_lowercase();
        if let Some(&sc) = local_map.get(&key) {
            cmd.kind = Some("skill".into());
            cmd.scope = Some(sc.into());
            continue;
        }
        if tool == ToolKind::Antigravity
            && matches!(
                cmd.name.as_str(),
                "agy-customizations" | "antigravity-guide" | "run-workflow" | "swarm"
            )
        {
            cmd.kind = Some("skill".into());
            cmd.scope = Some("system".into());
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

        let found = scan_tool_skills_with_home(ToolKind::Kiro, &sub, None, &host);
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
        classify_commands_with_home(ToolKind::Claude, &mut claude_cmds, &repo, None, &host);
        assert_eq!(claude_cmds[0].kind, None);
        assert_eq!(claude_cmds[1].kind.as_deref(), Some("skill"));
        assert_eq!(claude_cmds[1].scope.as_deref(), Some("repo"));

        let mut cursor_cmds = vec![
            SlashCommand { name: "simplify".into(), description: "Simplify (global)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "create-rule".into(), description: "Rules (builtin skill)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "my-cur".into(), description: "Custom (project skill)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "u-cur".into(), description: "User (user skill)".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(ToolKind::Cursor, &mut cursor_cmds, &repo, None, &host);
        assert_eq!(cursor_cmds[0].kind, None);
        assert_eq!((cursor_cmds[1].kind.as_deref(), cursor_cmds[1].scope.as_deref()), (Some("skill"), Some("system")));
        assert_eq!((cursor_cmds[2].kind.as_deref(), cursor_cmds[2].scope.as_deref()), (Some("skill"), Some("repo")));
        assert_eq!((cursor_cmds[3].kind.as_deref(), cursor_cmds[3].scope.as_deref()), (Some("skill"), Some("user")));

        let mut agy_cmds = vec![
            SlashCommand { name: "compact".into(), description: "Compact".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "swarm".into(), description: "Swarm".into(), hint: "".into(), kind: None, display_name: None, scope: None },
            SlashCommand { name: "windows-remote".into(), description: "Win".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(ToolKind::Antigravity, &mut agy_cmds, &repo, None, &host);
        assert_eq!(agy_cmds[0].kind, None);
        assert_eq!((agy_cmds[1].kind.as_deref(), agy_cmds[1].scope.as_deref()), (Some("skill"), Some("system")));
        assert_eq!((agy_cmds[2].kind.as_deref(), agy_cmds[2].scope.as_deref()), (Some("skill"), Some("user")));

        let mut qoder_cmds = vec![
            SlashCommand { name: "review-pr".into(), description: "Review".into(), hint: "".into(), kind: None, display_name: None, scope: None },
        ];
        classify_commands_with_home(ToolKind::Qoder, &mut qoder_cmds, &repo, None, &host);
        assert_eq!((qoder_cmds[0].kind.as_deref(), qoder_cmds[0].scope.as_deref()), (Some("skill"), Some("user")));
    }
}
