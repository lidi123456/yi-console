use super::{
    branch_already_exists, branch_not_found, git, git_ok, invalid_branch_name, is_safe_ref_token,
    main_repo_root, not_git_repo, repo_root,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use yi_proto::{error_codes, AppError};

/// Where new worktrees go (`DaemonSettings::worktree_root`, default `~/.yi-console/worktrees`)
pub fn worktree_root(settings: &yi_proto::DaemonSettings) -> std::path::PathBuf {
    match settings.worktree_root.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => crate::paths::expand(p),
        None => crate::paths::base_dir().join("worktrees"),
    }
}

pub(super) fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['-', '.'])
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Process-wide lock serializing `git branch -m` writes to shared `.git/config` across worktrees
static GIT_BRANCH_RENAME_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Prefix used exclusively for temporary placeholder worktree branches before auto/AI naming
pub const TEMPORARY_BRANCH_PREFIX: &str = "tmp";

/// Character cap for user-configured custom naming prompt rules
pub const MAX_CUSTOM_NAMING_PROMPT_CHARS: usize = 1_000;

/// Built-in default rules for first-turn AI session title naming
pub const DEFAULT_SESSION_NAMING_PROMPT: &str =
    "Write a concise session title (<= 40 characters, max 80) in the user's language summarizing the core task or question, without filler words or trailing punctuation.";

/// Built-in default rules for AI worktree branch naming (Conventional Branch format)
pub const DEFAULT_WORKTREE_NAMING_PROMPT: &str =
    "Use Conventional Branch format \"<type>/<slug>\" where <type> is one of feat, fix, refactor, docs, chore, perf, test (feat for new features, fix for bug fixes or troubleshooting, refactor for cleanup or optimization, docs for documentation, chore for maintenance/build/deps), and <slug> is 2 to 5 concise lowercase English kebab-case words summarizing the task (e.g. feat/custom-naming-prompt, fix/login-timeout).";

/// Effective directory / placeholder codename style (`None` -> `Nature`)
pub fn effective_worktree_codename_style(settings: &yi_proto::DaemonSettings) -> yi_proto::WorktreeCodenameStyle {
    settings.worktree_codename_style.unwrap_or_default()
}

/// Effective automatic worktree branch naming mode (`worktree_naming_mode` wins; falls back to legacy `worktree_auto_rename`)
pub fn effective_worktree_naming_mode(settings: &yi_proto::DaemonSettings) -> yi_proto::WorktreeNamingMode {
    if let Some(mode) = settings.worktree_naming_mode {
        return mode;
    }
    if settings.worktree_auto_rename == Some(false) {
        yi_proto::WorktreeNamingMode::Off
    } else {
        yi_proto::WorktreeNamingMode::Mcp
    }
}

/// Whether untitled sessions should be auto-named on the first turn via MCP (`session.rename`)
pub fn effective_session_auto_rename(settings: &yi_proto::DaemonSettings) -> bool {
    settings.session_auto_rename.unwrap_or(true)
}

/// Whether the AI may rename its own session title via MCP (`session.rename`)
pub fn effective_allow_ai_session_rename(settings: &yi_proto::DaemonSettings) -> bool {
    settings.allow_ai_session_rename.unwrap_or(true)
}

/// Whether the AI may rename its own managed worktree branch via MCP (`worktree.rename`)
pub fn effective_allow_ai_worktree_rename(settings: &yi_proto::DaemonSettings) -> bool {
    settings
        .allow_ai_worktree_rename
        .or(settings.allow_ai_session_rename)
        .unwrap_or(true)
}

fn escape_ascii_tag_ci(input: &str, needle: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(needle) {
        let start = pos + rel;
        out.push_str(&input[pos..start]);
        out.push_str(replacement);
        pos = start + needle.len();
    }
    out.push_str(&input[pos..]);
    out
}

fn escape_naming_wrapper_tags(input: &str) -> String {
    let step1 = escape_ascii_tag_ci(input, "</yi-session-naming>", "&lt;/yi-session-naming&gt;");
    escape_ascii_tag_ci(&step1, "<yi-session-naming>", "&lt;yi-session-naming&gt;")
}

fn effective_custom_prompt(raw: Option<&str>, default_prompt: &str) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => {
            let escaped = escape_naming_wrapper_tags(custom);
            let truncated: String = escaped.chars().take(MAX_CUSTOM_NAMING_PROMPT_CHARS).collect();
            let clean = truncated.trim();
            if clean.is_empty() {
                default_prompt.to_string()
            } else {
                clean.to_string()
            }
        }
        None => default_prompt.to_string(),
    }
}

/// True when the user configured a non-empty custom worktree branch naming prompt
pub fn has_custom_worktree_naming_prompt(settings: &yi_proto::DaemonSettings) -> bool {
    settings
        .worktree_naming_prompt
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

/// Effective session title naming rules (user custom prompt or built-in default)
pub fn effective_session_naming_prompt(settings: &yi_proto::DaemonSettings) -> String {
    effective_custom_prompt(settings.session_naming_prompt.as_deref(), DEFAULT_SESSION_NAMING_PROMPT)
}

/// Effective worktree branch naming rules (user custom prompt or built-in Conventional Branch default)
pub fn effective_worktree_naming_prompt(settings: &yi_proto::DaemonSettings) -> String {
    effective_custom_prompt(settings.worktree_naming_prompt.as_deref(), DEFAULT_WORKTREE_NAMING_PROMPT)
}

/// Format a temporary placeholder worktree branch (`tmp/<codename>`)
pub fn format_temporary_worktree_branch(codename: &str) -> String {
    let clean = codename.trim().trim_matches('/');
    if clean.is_empty() {
        TEMPORARY_BRANCH_PREFIX.to_string()
    } else if clean.starts_with(&format!("{TEMPORARY_BRANCH_PREFIX}/")) {
        clean.to_string()
    } else {
        format!("{TEMPORARY_BRANCH_PREFIX}/{clean}")
    }
}

const NATURE_ADJS: &[&str] = &[
    "amber", "azure", "birch", "brisk", "calm", "cedar", "clear", "cobalt", "coral", "crisp",
    "dawn", "ember", "fern", "flint", "frost", "golden", "harbor", "hazel", "ivory", "jade",
    "linden", "lunar", "maple", "misty", "moss", "noble", "olive", "opal", "pine", "quiet",
    "river", "sage", "silver", "slate", "solar", "swift", "tidal", "timber", "velvet", "wild",
];

const NATURE_NOUNS: &[&str] = &[
    "badger", "brook", "canyon", "comet", "crane", "creek", "delta", "eagle", "falcon", "finch",
    "fjord", "fox", "grove", "hawk", "heron", "island", "jay", "kestrel", "lagoon", "lark",
    "lynx", "meadow", "orca", "osprey", "otter", "owl", "peak", "pebble", "plover", "puma",
    "raven", "reef", "ridge", "robin", "sparrow", "spruce", "stone", "summit", "swift", "wren",
];

pub(super) const CITY_NAMES: &[&str] = &[
    "kyoto", "osaka", "tokyo", "zurich", "vienna", "prague", "lisbon", "porto", "seoul", "taipei",
    "oslo", "bergen", "dublin", "galway", "lyon", "nice", "milan", "turin", "verona", "naples",
    "venice", "munich", "berlin", "hamburg", "bremen", "basel", "bern", "geneva", "ghent", "bruges",
    "utrecht", "delft", "leiden", "aarhus", "malmo", "lund", "turku", "tallinn", "riga", "vilnius",
    "krakow", "gdansk", "warsaw", "brno", "graz", "salzburg", "innsbruck", "bilbao", "seville", "granada",
    "valencia", "malaga", "athens", "rhodes", "sofia", "zagreb", "split", "kobe", "nara", "sendai",
    "sapporo", "nagoya", "fukuoka", "suzhou", "hangzhou", "chengdu", "xiamen", "qingdao", "nanjing", "dalian",
    "sydney", "perth", "hobart", "darwin", "ottawa", "quebec", "halifax", "austin", "seattle", "denver",
    "boston", "miami",
];

/// Compute the per-repository worktree container directory `<root>/<repo_name>-<hash8>`
pub(crate) fn worktree_repo_dir(root: &Path, repo: &Path) -> std::path::PathBuf {
    let repo_name = repo
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".into());
    let repo_name: String = repo_name
        .chars()
        .map(|c| if c.is_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    let hash = format!("{:x}", md5::compute(repo.to_string_lossy().as_bytes()));
    root.join(format!("{repo_name}-{}", &hash[..8]))
}

fn existing_worktree_folders(repo_dir: &Path) -> HashSet<String> {
    let Ok(entries) = std::fs::read_dir(repo_dir) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_ascii_lowercase()))
        .collect()
}

/// Pick a collision-free readable codename (directory + temporary placeholder slug) for a repository worktree
pub fn pick_worktree_codename(
    root: &Path,
    cwd: &str,
    seed_id: &str,
    style: yi_proto::WorktreeCodenameStyle,
) -> String {
    let dir_input = crate::paths::expand(cwd);
    let repo = main_repo_root(&dir_input).or_else(|| repo_root(&dir_input));
    let used_dirs = repo
        .as_deref()
        .map(|r| existing_worktree_folders(&worktree_repo_dir(root, r)))
        .unwrap_or_default();
    let used_branches: HashSet<String> = repo
        .as_deref()
        .and_then(|r| list_local_branches(r).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|b| b.to_ascii_lowercase())
        .collect();

    let is_taken = |cand: &str| {
        if used_dirs.contains(&cand.to_ascii_lowercase()) {
            return true;
        }
        let branch = format_temporary_worktree_branch(cand).to_ascii_lowercase();
        let slash = format!("{branch}/");
        used_branches
            .iter()
            .any(|b| b == &branch || b.starts_with(&slash) || branch.starts_with(&format!("{b}/")))
    };

    let seed = if seed_id.trim().is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        seed_id.trim().to_string()
    };

    let fallback;
    match style {
        yi_proto::WorktreeCodenameStyle::ShortId => {
            let short_id: String = seed
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(8)
                .collect::<String>()
                .to_ascii_lowercase();
            let base = if short_id.is_empty() {
                "s-wt".to_string()
            } else {
                format!("s-{short_id}")
            };
            if !is_taken(&base) {
                return base;
            }
            fallback = base;
        }
        yi_proto::WorktreeCodenameStyle::Nature => {
            let digest = md5::compute(seed.as_bytes()).0;
            let a0 = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize;
            let n0 = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) as usize;
            fallback = format!(
                "{}-{}",
                NATURE_ADJS[a0 % NATURE_ADJS.len()],
                NATURE_NOUNS[n0 % NATURE_NOUNS.len()]
            );
            for i in 0..128usize {
                let adj = NATURE_ADJS[(a0 + i) % NATURE_ADJS.len()];
                let noun = NATURE_NOUNS[(n0 + i + (i / NATURE_ADJS.len())) % NATURE_NOUNS.len()];
                let cand = format!("{adj}-{noun}");
                if !is_taken(&cand) {
                    return cand;
                }
            }
        }
        yi_proto::WorktreeCodenameStyle::City => {
            let digest = md5::compute(seed.as_bytes()).0;
            let c0 = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize;
            fallback = CITY_NAMES[c0 % CITY_NAMES.len()].to_string();
            for i in 0..CITY_NAMES.len() {
                let cand = CITY_NAMES[(c0 + i) % CITY_NAMES.len()];
                if !is_taken(cand) {
                    return cand.to_string();
                }
            }
        }
    }
    for n in 2..=100 {
        let cand = format!("{fallback}-{n}");
        if !is_taken(&cand) {
            return cand;
        }
    }
    let uniq = &uuid::Uuid::new_v4().simple().to_string()[..6];
    format!("{fallback}-{uniq}")
}

/// Convert an explicit branch name into a filesystem-safe, collision-free folder name matching `safe_name`
pub fn sanitize_worktree_folder_name(root: &Path, cwd: &str, raw: &str) -> Option<String> {
    let mut cleaned = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            cleaned.push(ch);
            last_dash = false;
        } else if !cleaned.is_empty() && !last_dash {
            cleaned.push('-');
            last_dash = true;
        }
    }
    let trimmed: String = cleaned
        .trim_matches(['-', '.'])
        .chars()
        .take(48)
        .collect::<String>()
        .trim_end_matches(['-', '.'])
        .to_string();
    if !safe_name(&trimmed) {
        return None;
    }
    let dir_input = crate::paths::expand(cwd);
    let used_dirs = main_repo_root(&dir_input)
        .or_else(|| repo_root(&dir_input))
        .map(|r| existing_worktree_folders(&worktree_repo_dir(root, &r)))
        .unwrap_or_default();
    if !used_dirs.contains(&trimmed.to_ascii_lowercase()) {
        return Some(trimmed);
    }
    for n in 2..=100 {
        let cand = format!("{trimmed}-{n}");
        if safe_name(&cand) && !used_dirs.contains(&cand.to_ascii_lowercase()) {
            return Some(cand);
        }
    }
    None
}

fn is_cjk_char(c: char) -> bool {
    matches!(c, '\u{4e00}'..='\u{9fff}' | '\u{3040}'..='\u{30ff}' | '\u{ac00}'..='\u{d7af}')
}

fn join_slug_tokens(tokens: &[String], max_tokens: usize, max_len: usize) -> Option<String> {
    let mut out = String::new();
    for tok in tokens.iter().take(max_tokens) {
        if out.is_empty() {
            if tok.len() > max_len {
                out.push_str(&tok[..max_len]);
                break;
            }
            out.push_str(tok);
        } else if out.len() + 1 + tok.len() <= max_len {
            out.push('-');
            out.push_str(tok);
        } else {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    (out.len() >= 3).then_some(out)
}

/// Normalize free text into a concise lowercase ASCII kebab-case slug
pub fn sanitize_branch_slug(raw: &str) -> Option<String> {
    const FILLERS: &[&str] = &[
        "a", "an", "the", "in", "on", "at", "to", "for", "of", "by", "with", "and", "or", "is",
        "are", "be", "this", "that", "it", "when", "after", "before", "from", "into", "please",
        "can", "you", "help", "me", "my", "our", "we", "i",
    ];
    const STOP_SINGLE: &[&str] = &[
        "the", "fix", "feat", "add", "test", "tests", "new", "ok", "hi", "hello", "ai", "pr",
        "help", "please", "update", "check", "bug", "code", "file", "files", "issue",
    ];

    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))?;
    let mut tokens: Vec<String> = Vec::new();
    for word in line.split_whitespace() {
        let low_raw = word.trim_matches(|c: char| "`'\"()[]{}<>,:;!?".contains(c));
        if low_raw.starts_with("http://") || low_raw.starts_with("https://") {
            continue;
        }
        let mut cur = String::new();
        for ch in low_raw.chars() {
            if ch.is_ascii_alphanumeric() {
                cur.push(ch.to_ascii_lowercase());
            } else if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            tokens.push(cur);
        }
    }
    if tokens.len() > 3 {
        let filtered: Vec<String> = tokens
            .iter()
            .filter(|t| !FILLERS.contains(&t.as_str()))
            .cloned()
            .collect();
        if filtered.len() >= 2 {
            tokens = filtered;
        }
    }
    let slug = join_slug_tokens(&tokens, 5, 36)?;
    if !slug.contains('-') && STOP_SINGLE.contains(&slug.as_str()) {
        return None;
    }
    Some(slug)
}

/// Deterministic semantic branch extraction from an initial prompt or session title (e.g. `fix/login-timeout`, `feat/add-oauth`)
pub fn derive_semantic_branch(text: &str) -> Option<String> {
    const CANONICAL_PREFIXES: &[&str] = &["fix", "feat", "refactor", "docs", "chore", "perf", "test"];
    const FIX_VERBS: &[&str] = &[
        "bugfix", "hotfix", "debug", "resolve", "patch", "repair", "investigate", "troubleshoot",
    ];
    const FEAT_VERBS: &[&str] = &[
        "add", "implement", "support", "create", "introduce", "enable", "build",
    ];
    const REFACTOR_VERBS: &[&str] = &[
        "cleanup", "clean", "optimize", "improve", "simplify", "restructure", "rewrite",
    ];
    const DOCS_VERBS: &[&str] = &["doc", "document", "readme"];
    const FIX_SYMPTOMS: &[&str] = &[
        "crash", "bug", "error", "exception", "panic", "broken", "regression",
    ];

    let base = sanitize_branch_slug(text)?;
    let parts: Vec<&str> = base.split('-').collect();
    if parts.is_empty() {
        return None;
    }
    let first = parts[0];
    if parts.len() >= 2 && CANONICAL_PREFIXES.contains(&first) {
        let rest: Vec<String> = parts[1..].iter().map(|s| (*s).to_string()).collect();
        if let Some(slug) = join_slug_tokens(&rest, 5, 36) {
            return Some(format!("{first}/{slug}"));
        }
    }
    if parts.len() >= 2 {
        let mapped = if FIX_VERBS.contains(&first) {
            Some("fix")
        } else if FEAT_VERBS.contains(&first) {
            Some("feat")
        } else if REFACTOR_VERBS.contains(&first) {
            Some("refactor")
        } else if DOCS_VERBS.contains(&first) {
            Some("docs")
        } else {
            None
        };
        if let Some(act) = mapped {
            let rest_slice = if parts.get(1) == Some(&act) { &parts[2..] } else { &parts[1..] };
            let rest: Vec<String> = rest_slice.iter().map(|s| (*s).to_string()).collect();
            if let Some(slug) = join_slug_tokens(&rest, 5, 36) {
                return Some(format!("{act}/{slug}"));
            }
        }
    }
    if parts.iter().any(|p| FIX_SYMPTOMS.contains(p)) && base != "fix" {
        return Some(format!("fix/{base}"));
    }
    Some(base)
}

/// True when the prompt/title is primarily non-CJK and yielded an informative semantic branch without needing an LLM call
pub fn is_strong_ascii_branch(source: &str, branch: &str) -> bool {
    let cjk_count = source.chars().filter(|&c| is_cjk_char(c)).count();
    if cjk_count >= 2 {
        return false;
    }
    branch.contains('/') || branch.contains('-') || branch.len() >= 6
}

/// Parse and sanitize a generated or MCP-provided branch name (preserving semantic prefixes such as `feat/xxx`, `fix/xxx`, or custom team prefixes)
pub fn parse_generated_branch_name(raw: &str) -> Option<String> {
    const STOP_SINGLE: &[&str] = &[
        "the", "fix", "feat", "refactor", "docs", "chore", "perf", "add", "test", "tests", "new",
        "ok", "hi", "hello", "ai", "pr", "help", "please", "update", "check", "bug", "code",
        "file", "files", "issue", "tmp", "branch",
    ];

    let candidate = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .last()?;
    let cleaned = candidate
        .trim_matches(|c: char| "`'\"()[]{}.,:;!?".contains(c))
        .trim();
    if cleaned.is_empty()
        || cleaned.starts_with(['/', '\\'])
        || cleaned.ends_with(['/', '\\'])
        || cleaned.contains("..")
        || cleaned.contains("@{")
    {
        return None;
    }

    let mut segments: Vec<String> = Vec::new();
    for seg in cleaned.split(['/', '\\']) {
        let seg = seg.trim();
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        let mut out = String::new();
        let mut last_dash = false;
        for ch in seg.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.') {
                out.push(ch);
                last_dash = false;
            } else if ch == '-' || ch.is_whitespace() || !ch.is_ascii() || ch.is_ascii_punctuation() {
                if !out.is_empty() && !last_dash {
                    out.push('-');
                    last_dash = true;
                }
            }
        }
        let trimmed = out.trim_matches(['-', '.']);
        if trimmed.is_empty() || trimmed.to_ascii_lowercase().ends_with(".lock") {
            return None;
        }
        segments.push(trimmed.to_string());
        if segments.len() > 4 {
            return None;
        }
    }
    if segments.is_empty() {
        return None;
    }
    let mut joined = segments.join("/");
    if joined.len() > 80 {
        joined.truncate(80);
        joined = joined.trim_end_matches(['-', '.', '/']).to_string();
    }
    if joined.is_empty()
        || joined.starts_with('-')
        || joined.eq_ignore_ascii_case("head")
        || !is_safe_ref_token(&joined)
    {
        return None;
    }
    // Re-validate segments after truncation (e.g. 80-char cut landing on `.lock` or empty/dot segment)
    for seg in joined.split('/') {
        let trimmed = seg.trim_matches(['-', '.']);
        if seg.is_empty()
            || trimmed.is_empty()
            || seg == "."
            || seg == ".."
            || seg.to_ascii_lowercase().ends_with(".lock")
        {
            return None;
        }
    }
    if !joined.contains('/') && !joined.contains('-') {
        let low = joined.to_ascii_lowercase();
        if low.len() < 3 || STOP_SINGLE.contains(&low.as_str()) {
            return None;
        }
    } else if joined.contains('/') {
        let last = joined.rsplit('/').next().unwrap_or("");
        if last.is_empty() || joined.len() < 4 {
            return None;
        }
    }
    Some(joined)
}

/// Read the checked-out short branch name for `cwd`, or None when detached / not a git repo
pub fn current_branch(cwd: &Path) -> Option<String> {
    let root = repo_root(cwd)?;
    git_ok(&root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// True when the checked-out branch in `cwd` tracks a remote upstream branch
pub fn has_upstream(cwd: &Path) -> bool {
    let Some(root) = repo_root(cwd) else {
        return false;
    };
    git(&root, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .is_ok_and(|o| o.status.success())
}

fn list_local_branches(repo: &Path) -> Result<Vec<String>> {
    let out = git_ok(repo, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}

fn resolve_available_branch_name_excluding(
    repo: &Path,
    desired: &str,
    exclude_exact: Option<&str>,
) -> Result<String> {
    let all = list_local_branches(repo)?;
    let existing: HashSet<String> = all
        .into_iter()
        .filter(|b| exclude_exact != Some(b.as_str()))
        .map(|b| b.to_ascii_lowercase())
        .collect();
    let mut blocked = existing.clone();
    for br in &existing {
        let segs: Vec<&str> = br.split('/').collect();
        for idx in 1..segs.len() {
            blocked.insert(segs[..idx].join("/"));
        }
    }
    let segs: Vec<&str> = desired.split('/').collect();
    let blocked_by_parent = (1..segs.len()).any(|idx| existing.contains(&segs[..idx].join("/").to_ascii_lowercase()));
    let base = if blocked_by_parent { segs.join("-") } else { desired.to_string() };
    if !blocked.contains(&base.to_ascii_lowercase()) {
        return Ok(base);
    }
    for n in 2..=100 {
        let cand = format!("{base}-{n}");
        if !blocked.contains(&cand.to_ascii_lowercase()) {
            return Ok(cand);
        }
    }
    Err(AppError::coded(
        error_codes::CONFLICT,
        "git.noAvailableBranchName",
        format!("Could not find an available branch name for: {desired}"),
    )
    .param("name", desired)
    .into())
}

/// Pick `desired` if unused (and free of slash-ref hierarchy conflicts), else append `-2`..`-100`
pub fn resolve_available_branch_name(repo: &Path, desired: &str) -> Result<String> {
    resolve_available_branch_name_excluding(repo, desired, None)
}

/// Rename a local branch via `git branch -m` (optionally resolving collisions for background auto-renames)
pub fn rename_branch(
    cwd: &str,
    old_branch: Option<&str>,
    new_branch: &str,
    resolve_collision: bool,
) -> Result<Value> {
    let dir = crate::paths::expand(cwd);
    let root = repo_root(&dir).ok_or_else(not_git_repo)?;
    let new_branch = new_branch.trim();
    if new_branch.is_empty()
        || new_branch.starts_with('-')
        || git_ok(&root, &["check-ref-format", "--branch", new_branch]).is_err()
    {
        return Err(invalid_branch_name(new_branch));
    }
    let old = match old_branch.map(str::trim).filter(|s| !s.is_empty()) {
        Some(o) => {
            if o.starts_with('-') {
                return Err(invalid_branch_name(o));
            }
            if !git(&root, &["show-ref", "--verify", "-q", &format!("refs/heads/{o}")])
                .is_ok_and(|out| out.status.success())
            {
                return Err(branch_not_found(o));
            }
            o.to_string()
        }
        None => current_branch(&root).ok_or_else(|| {
            AppError::coded(
                error_codes::CONFLICT,
                "git.detachedHeadRename",
                "HEAD is detached; cannot rename branch",
            )
        })?,
    };
    if old == new_branch {
        return Ok(json!({ "oldBranch": old, "branch": new_branch, "changed": false }));
    }

    let _guard = GIT_BRANCH_RENAME_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let target = if resolve_collision {
        resolve_available_branch_name_excluding(&root, new_branch, Some(&old))?
    } else {
        let branches = list_local_branches(&root)?;
        let others: Vec<&str> = branches
            .iter()
            .map(String::as_str)
            .filter(|b| *b != old)
            .collect();
        let new_low = new_branch.to_ascii_lowercase();
        let same_ci_self = old.eq_ignore_ascii_case(new_branch);
        if others
            .iter()
            .any(|b| *b == new_branch || (!same_ci_self && b.eq_ignore_ascii_case(new_branch)))
        {
            return Err(branch_already_exists(new_branch));
        }
        let new_slash = format!("{new_low}/");
        if others.iter().any(|b| {
            let b_low = b.to_ascii_lowercase();
            b_low.starts_with(&new_slash) || new_low.starts_with(&format!("{b_low}/"))
        }) {
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "git.branchHierarchyConflict",
                format!("Branch name conflicts with an existing branch hierarchy: {new_branch}"),
            )
            .param("branch", new_branch)
            .into());
        }
        new_branch.to_string()
    };

    if let Err(err) = git_ok(&root, &["branch", "-m", "--", &old, &target]) {
        // Git can move the ref before failing on a locked `.git/config`; confirm actual ref state
        let old_exists = git(&root, &["show-ref", "--verify", "-q", &format!("refs/heads/{old}")])
            .is_ok_and(|o| o.status.success());
        let new_exists = git(&root, &["show-ref", "--verify", "-q", &format!("refs/heads/{target}")])
            .is_ok_and(|o| o.status.success());
        if old_exists || !new_exists {
            return Err(err);
        }
    }
    Ok(json!({ "oldBranch": old, "branch": target, "changed": true }))
}
