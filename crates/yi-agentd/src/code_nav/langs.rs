//! Config-driven language specification registry (`languages.json` + optional user override at
//! `~/.yi-console/code-nav-langs.json`), comment/scope scanners, definition extraction, and
//! lexical local-binding analysis.

use super::{
    contains_whole_word, line_spans, mtime_ms, trunc_chars, utf16_col, utf16_col_to_byte,
    utf16_len, IndexedDef, MAX_PREVIEW_CHARS,
};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub(crate) type LangId = Arc<str>;

pub(crate) const LANG_JSTS: &str = "jsts";
pub(crate) const LANG_RUST: &str = "rust";
pub(crate) const LANG_PYTHON: &str = "python";
pub(crate) const LANG_GO: &str = "go";
pub(crate) const LANG_JVM: &str = "jvm";
pub(crate) const LANG_CSTYLE: &str = "cstyle";
pub(crate) const LANG_LUA: &str = "lua";
pub(crate) const LANG_SWIFT: &str = "swift";
pub(crate) const LANG_DART: &str = "dart";
pub(crate) const LANG_ZIG: &str = "zig";
pub(crate) const LANG_PHP: &str = "php";
pub(crate) const LANG_CSS: &str = "css";
pub(crate) const LANG_OTHER: &str = "other";

const BUILTIN_LANGUAGES_JSON: &str = include_str!("languages.json");
const MAX_USER_CONFIG_BYTES: u64 = 1024 * 1024;
const USER_CONFIG_FILENAME: &str = "code-nav-langs.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ScopeModel {
    Brace,
    Indent,
    LuaEnd,
    Markdown,
    Flat,
}

impl Default for ScopeModel {
    fn default() -> Self {
        Self::Brace
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CommentStyle {
    SlashStar,
    Hash,
    HashTriple,
    SlashAndHash,
    Lua,
    Sql,
    #[serde(alias = "powerShell")]
    Powershell,
    Css,
    None,
}

impl Default for CommentStyle {
    fn default() -> Self {
        Self::SlashStar
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExportPolicy {
    Always,
    Prefix(Vec<String>),
    NotPrefix(Vec<String>),
    GoUpper,
    NotLeadingUnderscore,
}

impl Default for ExportPolicy {
    fn default() -> Self {
        Self::Always
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DepthReq {
    Any,
    TopLevel,
    TopLevelOrExported,
    TopLevelOrDirectMember,
    TopLevelContainerOrExp,
    InContainer,
}

impl Default for DepthReq {
    fn default() -> Self {
        Self::Any
    }
}

#[derive(Debug, Clone)]
pub(crate) enum KindRule {
    Fixed(&'static str),
    MethodIfContainer(&'static str),
    FromKeyword {
        pairs: Vec<(String, &'static str)>,
        default: &'static str,
        case_insensitive: bool,
    },
    FromCapture {
        group: usize,
        pairs: Vec<(String, &'static str)>,
        default: &'static str,
        case_insensitive: bool,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct DefRule {
    pub(crate) re: Regex,
    pub(crate) name_group: usize,
    pub(crate) container_group: Option<usize>,
    pub(crate) kind: KindRule,
    pub(crate) depth: DepthReq,
    pub(crate) opens_container: bool,
    pub(crate) container_only: bool,
    pub(crate) export: Option<ExportPolicy>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ImportLineMatcher {
    pub(crate) prefixes: Vec<String>,
    pub(crate) contains: Vec<String>,
    pub(crate) pattern: Option<Regex>,
}

impl ImportLineMatcher {
    fn is_match(&self, trimmed: &str) -> bool {
        if self.prefixes.iter().any(|p| trimmed.starts_with(p.as_str())) {
            return true;
        }
        if self.contains.iter().any(|c| trimmed.contains(c.as_str())) {
            return true;
        }
        if let Some(ref re) = self.pattern {
            if re.is_match(trimmed) {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImportPatternRule {
    pub(crate) re: Regex,
    pub(crate) path_group: usize,
    pub(crate) alias_group: Option<usize>,
    pub(crate) field_group: Option<usize>,
    pub(crate) ignore_prefixes: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct LangSpec {
    pub(crate) id: LangId,
    pub(crate) extensions: Vec<String>,
    pub(crate) is_code: bool,
    pub(crate) scope_model: ScopeModel,
    pub(crate) comment_style: CommentStyle,
    pub(crate) default_export: ExportPolicy,
    pub(crate) import_line: ImportLineMatcher,
    pub(crate) import_patterns: Vec<ImportPatternRule>,
    pub(crate) dot_to_slash: bool,
    pub(crate) module_extensions: Vec<String>,
    pub(crate) rules: Vec<DefRule>,
}

// ---------- JSON deserialization schema ----------

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum LangConfigFile {
    Wrapped { languages: Vec<LangSpecConfig> },
    List(Vec<LangSpecConfig>),
}

impl LangConfigFile {
    fn into_vec(self) -> Vec<LangSpecConfig> {
        match self {
            Self::Wrapped { languages } => languages,
            Self::List(list) => list,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LangSpecConfig {
    id: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    extensions: Vec<String>,
    #[serde(default = "default_true")]
    is_code: bool,
    #[serde(default)]
    scope: ScopeModel,
    #[serde(default)]
    comments: CommentStyle,
    #[serde(default)]
    export: ExportPolicy,
    #[serde(default)]
    import_line: Option<ImportLineConfig>,
    #[serde(default)]
    import_patterns: Vec<ImportPatternConfig>,
    #[serde(default)]
    dot_to_slash: bool,
    #[serde(default)]
    module_extensions: Vec<String>,
    #[serde(default)]
    rules: Vec<DefRuleConfig>,
}

fn default_true() -> bool {
    true
}
fn default_name_group() -> usize {
    1
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportLineConfig {
    #[serde(default)]
    prefixes: Vec<String>,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    pattern: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportPatternConfig {
    pattern: String,
    #[serde(default = "default_name_group")]
    path_group: usize,
    #[serde(default)]
    alias_group: Option<usize>,
    #[serde(default)]
    field_group: Option<usize>,
    #[serde(default)]
    ignore_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KindMapConfig {
    #[serde(default)]
    group: Option<usize>,
    #[serde(default)]
    map: HashMap<String, String>,
    #[serde(default)]
    default: String,
    #[serde(default)]
    case_insensitive: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefRuleConfig {
    pattern: String,
    #[serde(default = "default_name_group")]
    name_group: usize,
    #[serde(default)]
    container_group: Option<usize>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    kind_from_keyword: Option<KindMapConfig>,
    #[serde(default)]
    kind_from_capture: Option<KindMapConfig>,
    #[serde(default)]
    depth: DepthReq,
    #[serde(default)]
    opens_container: bool,
    #[serde(default)]
    container_only: bool,
    #[serde(default)]
    export: Option<ExportPolicy>,
}

fn intern_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "function" | "func" => "function",
        "method" => "method",
        "class" => "class",
        "struct" => "struct",
        "interface" | "trait" | "protocol" => "interface",
        "enum" => "enum",
        "type" => "type",
        "module" => "module",
        "impl" => "impl",
        "const" | "var" | "variable" => "const",
        "selector" => "selector",
        "heading" => "heading",
        _ => "function",
    }
}

fn compile_lang_spec(cfg: &LangSpecConfig) -> Option<LangSpec> {
    let id_clean = cfg.id.trim().to_ascii_lowercase();
    if id_clean.is_empty() || id_clean == LANG_OTHER {
        return None;
    }
    let extensions: Vec<String> = cfg
        .extensions
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    if extensions.is_empty() {
        return None;
    }
    let import_line = match &cfg.import_line {
        Some(il) => ImportLineMatcher {
            prefixes: il.prefixes.clone(),
            contains: il.contains.clone(),
            pattern: il.pattern.as_deref().and_then(|p| Regex::new(p).ok()),
        },
        None => ImportLineMatcher::default(),
    };
    let mut import_patterns = Vec::new();
    for ip in &cfg.import_patterns {
        if let Ok(re) = Regex::new(&ip.pattern) {
            import_patterns.push(ImportPatternRule {
                re,
                path_group: ip.path_group,
                alias_group: ip.alias_group,
                field_group: ip.field_group,
                ignore_prefixes: ip.ignore_prefixes.clone(),
            });
        }
    }
    let mut rules = Vec::with_capacity(cfg.rules.len());
    for rc in &cfg.rules {
        let Ok(re) = Regex::new(&rc.pattern) else {
            continue;
        };
        let kind = if let Some(ref km) = rc.kind_from_capture {
            let mut pairs: Vec<(String, &'static str)> = km
                .map
                .iter()
                .map(|(k, v)| (k.clone(), intern_kind(v)))
                .collect();
            pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
            KindRule::FromCapture {
                group: km.group.unwrap_or(1),
                pairs,
                default: intern_kind(&km.default),
                case_insensitive: km.case_insensitive,
            }
        } else if let Some(ref km) = rc.kind_from_keyword {
            let mut pairs: Vec<(String, &'static str)> = km
                .map
                .iter()
                .map(|(k, v)| (k.clone(), intern_kind(v)))
                .collect();
            pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
            KindRule::FromKeyword {
                pairs,
                default: intern_kind(&km.default),
                case_insensitive: km.case_insensitive,
            }
        } else {
            match rc.kind.as_deref().unwrap_or("function") {
                "methodIfContainer" => KindRule::MethodIfContainer("function"),
                other => KindRule::Fixed(intern_kind(other)),
            }
        };
        rules.push(DefRule {
            re,
            name_group: rc.name_group,
            container_group: rc.container_group,
            kind,
            depth: rc.depth,
            opens_container: rc.opens_container || rc.container_only,
            container_only: rc.container_only,
            export: rc.export.clone(),
        });
    }
    Some(LangSpec {
        id: Arc::from(id_clean.as_str()),
        extensions,
        is_code: cfg.is_code,
        scope_model: cfg.scope,
        comment_style: cfg.comments,
        default_export: cfg.export.clone(),
        import_line,
        import_patterns,
        dot_to_slash: cfg.dot_to_slash,
        module_extensions: cfg.module_extensions.clone(),
        rules,
    })
}

pub(crate) struct LangRegistry {
    pub(crate) generation: u64,
    specs: HashMap<String, LangSpec>,
    ext_map: HashMap<String, LangId>,
    other_id: LangId,
}

impl LangRegistry {
    fn from_configs(configs: &[LangSpecConfig], generation: u64) -> Self {
        let mut specs: HashMap<String, LangSpec> = HashMap::new();
        let mut ext_map: HashMap<String, LangId> = HashMap::new();
        for cfg in configs {
            if cfg.disabled {
                let id_clean = cfg.id.trim().to_ascii_lowercase();
                if let Some(old) = specs.remove(&id_clean) {
                    for ext in old.extensions {
                        if ext_map.get(&ext).is_some_and(|v| v.as_ref() == old.id.as_ref()) {
                            ext_map.remove(&ext);
                        }
                    }
                }
                continue;
            }
            if let Some(spec) = compile_lang_spec(cfg) {
                if let Some(old) = specs.remove(spec.id.as_ref()) {
                    for ext in old.extensions {
                        if ext_map.get(&ext).is_some_and(|v| v.as_ref() == old.id.as_ref()) {
                            ext_map.remove(&ext);
                        }
                    }
                }
                for ext in &spec.extensions {
                    ext_map.insert(ext.clone(), spec.id.clone());
                }
                specs.insert(spec.id.to_string(), spec);
            }
        }
        Self {
            generation,
            specs,
            ext_map,
            other_id: Arc::from(LANG_OTHER),
        }
    }

    pub(crate) fn lang_for_path(&self, path: &str) -> LangId {
        let base = if cfg!(windows) {
            path.rsplit(['/', '\\']).next().unwrap_or(path)
        } else {
            path.rsplit('/').next().unwrap_or(path)
        };
        let Some((_, ext)) = base.rsplit_once('.') else {
            return self.other_id.clone();
        };
        let lower = ext.to_ascii_lowercase();
        self.ext_map
            .get(&lower)
            .cloned()
            .unwrap_or_else(|| self.other_id.clone())
    }

    pub(crate) fn spec(&self, lang_id: &str) -> Option<&LangSpec> {
        self.specs.get(lang_id)
    }

    pub(crate) fn is_code(&self, lang_id: &str) -> bool {
        self.specs.get(lang_id).is_some_and(|s| s.is_code)
    }

    pub(crate) fn is_other(lang_id: &str) -> bool {
        lang_id == LANG_OTHER
    }
}

struct SharedRegexes {
    lua_colon_fn: Regex,
    lua_dot_fn: Regex,
    lua_plain_fn: Regex,
    lua_dot_assign_fn: Regex,
    lua_var_assign_fn: Regex,
    lua_table_open: Regex,
    lua_return_table: Regex,
    lua_table_field_fn: Regex,
    lua_table_field_val: Regex,
    lua_dot_const: Regex,
    lua_local_var: Regex,
    lua_global_var: Regex,
    md_head: Regex,
}

fn shared_regexes() -> &'static SharedRegexes {
    static RE: OnceLock<SharedRegexes> = OnceLock::new();
    RE.get_or_init(|| SharedRegexes {
        lua_colon_fn: Regex::new(
            r"^\s*function\s+(?:[A-Za-z_]\w*\s*\.\s*)*([A-Za-z_]\w*)\s*:\s*([A-Za-z_]\w*)\s*\(",
        )
        .unwrap(),
        lua_dot_fn: Regex::new(
            r"^\s*function\s+(?:[A-Za-z_]\w*\s*\.\s*)*([A-Za-z_]\w*)\s*\.\s*([A-Za-z_]\w*)\s*\(",
        )
        .unwrap(),
        lua_plain_fn: Regex::new(r"^\s*(?:local\s+)?function\s+([A-Za-z_]\w*)\s*\(").unwrap(),
        lua_dot_assign_fn: Regex::new(
            r"^\s*(?:[A-Za-z_]\w*\s*\.\s*)*([A-Za-z_]\w*)\s*\.\s*([A-Za-z_]\w*)\s*=\s*function\s*\(",
        )
        .unwrap(),
        lua_var_assign_fn: Regex::new(r"^\s*(?:local\s+)?([A-Za-z_]\w*)\s*=\s*function\s*\(")
            .unwrap(),
        lua_table_open: Regex::new(r"^\s*(?:local\s+)?([A-Za-z_]\w*)\s*=\s*\{").unwrap(),
        lua_return_table: Regex::new(r"^\s*return\s*\{").unwrap(),
        lua_table_field_fn: Regex::new(r"^\s+([A-Za-z_]\w*)\s*=\s*function\s*\(").unwrap(),
        lua_table_field_val: Regex::new(r"^\s+([A-Za-z_]\w*)\s*=\s*[^=]").unwrap(),
        lua_dot_const: Regex::new(
            r"^\s*(?:[A-Za-z_]\w*\s*\.\s*)*([A-Za-z_]\w*)\s*\.\s*([A-Za-z_]\w*)\s*=\s*[^=]",
        )
        .unwrap(),
        lua_local_var: Regex::new(r"^\s*local\s+([A-Za-z_]\w*)\b").unwrap(),
        lua_global_var: Regex::new(r"^([A-Za-z_]\w*)\s*=\s*[^=]").unwrap(),
        md_head: Regex::new(r"^(#{1,6})\s+(.+?)\s*#*\s*$").unwrap(),
    })
}

fn builtin_configs() -> &'static [LangSpecConfig] {
    static CFGS: OnceLock<Vec<LangSpecConfig>> = OnceLock::new();
    CFGS.get_or_init(|| {
        serde_json::from_str::<LangConfigFile>(BUILTIN_LANGUAGES_JSON)
            .expect("embedded code_nav/languages.json must be valid")
            .into_vec()
    })
}

pub(crate) fn builtin_registry() -> Arc<LangRegistry> {
    static REG: OnceLock<Arc<LangRegistry>> = OnceLock::new();
    REG.get_or_init(|| Arc::new(LangRegistry::from_configs(builtin_configs(), 0)))
        .clone()
}

struct CachedUserRegistry {
    path: PathBuf,
    mtime: i64,
    size: u64,
    reg: Arc<LangRegistry>,
}

static USER_REG_CACHE: Mutex<Option<CachedUserRegistry>> = Mutex::new(None);
static NEXT_REG_GEN: AtomicU64 = AtomicU64::new(1);

/// Build a registry merging built-in `languages.json` with an arbitrary JSON config string (used by
/// user override loader and tests).
pub(crate) fn registry_with_overlay_json(overlay_json: &str) -> Result<Arc<LangRegistry>, String> {
    let parsed: LangConfigFile =
        serde_json::from_str(overlay_json).map_err(|e| format!("invalid code-nav-langs.json: {e}"))?;
    let mut merged = builtin_configs().to_vec();
    merged.extend(parsed.into_vec());
    let gen = NEXT_REG_GEN.fetch_add(1, Ordering::Relaxed);
    Ok(Arc::new(LangRegistry::from_configs(&merged, gen)))
}

/// Return the currently active language registry, hot-reloading `~/.yi-console/code-nav-langs.json`
/// whenever its `(path, mtime, size)` changes.
pub(crate) fn active_registry() -> Arc<LangRegistry> {
    let user_path = crate::paths::base_dir().join(USER_CONFIG_FILENAME);
    let Ok(meta) = std::fs::metadata(&user_path) else {
        let mut guard = USER_REG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        return builtin_registry();
    };
    if !meta.is_file() || meta.len() > MAX_USER_CONFIG_BYTES {
        return builtin_registry();
    }
    let mt = mtime_ms(&meta);
    let sz = meta.len();
    {
        let guard = USER_REG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.path == user_path && cached.mtime == mt && cached.size == sz {
                return cached.reg.clone();
            }
        }
    }
    let reg = std::fs::read_to_string(&user_path)
        .ok()
        .and_then(|raw| registry_with_overlay_json(&raw).ok())
        .unwrap_or_else(builtin_registry);
    let mut guard = USER_REG_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(CachedUserRegistry {
        path: user_path,
        mtime: mt,
        size: sz,
        reg: reg.clone(),
    });
    reg
}

pub(crate) fn is_import_line(reg: &LangRegistry, lang_id: &str, trimmed: &str) -> bool {
    if lang_id == LANG_JSTS {
        return (trimmed.starts_with("import ") && !trimmed.starts_with("import("))
            || (trimmed.starts_with("export ") && trimmed.contains(" from "));
    }
    reg.spec(lang_id)
        .is_some_and(|s| s.import_line.is_match(trimmed))
}

fn is_control_kw(name: &str) -> bool {
    matches!(
        name,
        "if" | "for"
            | "while"
            | "switch"
            | "catch"
            | "return"
            | "else"
            | "elseif"
            | "do"
            | "then"
            | "end"
            | "repeat"
            | "until"
            | "try"
            | "with"
            | "function"
            | "new"
            | "sizeof"
            | "typeof"
            | "await"
            | "match"
            | "guard"
            | "defer"
    )
}

fn eval_export(policy: &ExportPolicy, trimmed: &str, name: &str) -> bool {
    match policy {
        ExportPolicy::Always => true,
        ExportPolicy::Prefix(prefixes) => prefixes.iter().any(|p| trimmed.starts_with(p.as_str())),
        ExportPolicy::NotPrefix(prefixes) => {
            !prefixes.iter().any(|p| trimmed.starts_with(p.as_str()))
        }
        ExportPolicy::GoUpper => name.chars().next().is_some_and(|ch| ch.is_ascii_uppercase()),
        ExportPolicy::NotLeadingUnderscore => !name.starts_with('_'),
    }
}

fn eval_kind(
    rule: &DefRule,
    caps: &regex::Captures<'_>,
    trimmed: &str,
    has_container: bool,
) -> &'static str {
    match &rule.kind {
        KindRule::Fixed(k) => k,
        KindRule::MethodIfContainer(fallback) => {
            if has_container {
                "method"
            } else {
                fallback
            }
        }
        KindRule::FromKeyword {
            pairs,
            default,
            case_insensitive,
        } => {
            for (kw, kind) in pairs {
                let matched = if *case_insensitive {
                    trimmed
                        .to_ascii_lowercase()
                        .contains(&kw.to_ascii_lowercase())
                } else {
                    trimmed.contains(kw.as_str())
                };
                if matched {
                    return kind;
                }
            }
            default
        }
        KindRule::FromCapture {
            group,
            pairs,
            default,
            case_insensitive,
        } => {
            if let Some(val) = caps.get(*group).map(|m| m.as_str()) {
                for (kw, kind) in pairs {
                    let matched = if *case_insensitive {
                        val.eq_ignore_ascii_case(kw.as_str())
                    } else {
                        val == kw.as_str()
                    };
                    if matched {
                        return kind;
                    }
                }
            }
            default
        }
    }
}

fn check_depth(
    req: DepthReq,
    pre_depth: i32,
    has_container: bool,
    is_direct_member: bool,
    exported: bool,
) -> bool {
    match req {
        DepthReq::Any => true,
        DepthReq::TopLevel => pre_depth == 0,
        DepthReq::TopLevelOrExported => pre_depth == 0 || exported,
        DepthReq::TopLevelOrDirectMember => pre_depth == 0 || is_direct_member,
        DepthReq::TopLevelContainerOrExp => pre_depth == 0 || has_container || exported,
        DepthReq::InContainer => has_container,
    }
}

fn push_def(
    out: &mut Vec<IndexedDef>,
    line_num: usize,
    orig_line: &str,
    m: regex::Match<'_>,
    kind: &'static str,
    container: Option<String>,
    exported: bool,
) {
    let name = m.as_str().to_string();
    if name.is_empty() || is_control_kw(&name) {
        return;
    }
    let col = utf16_col(orig_line, m.start());
    let len = utf16_len(&name);
    out.push(IndexedDef {
        name,
        kind,
        line: line_num,
        col,
        len,
        container,
        exported,
        preview: trunc_chars(orig_line, MAX_PREVIEW_CHARS),
    });
}

/// Count net `{` minus `}` on a line whose comments and strings have already been masked out.
fn raw_brace_delta(masked: &str) -> i32 {
    let mut delta = 0i32;
    for b in masked.bytes() {
        match b {
            b'{' => delta += 1,
            b'}' => delta -= 1,
            _ => {}
        }
    }
    delta
}

/// Scan a single line for `{`/`}` depth events while honoring `style`'s line comments,
/// block comments (`/* ... */`, `<# ... #>`), and string literals.
/// Returns `(trace, delta, has_code)` where `has_code` is true iff at least one
/// non-whitespace byte appeared outside comments.
fn scan_brace_line(
    line: &str,
    style: CommentStyle,
    in_block_comment: &mut bool,
    base: i32,
) -> (Vec<(usize, i32)>, i32, bool) {
    let bytes = line.as_bytes();
    let delims = block_comment_delims(style).map(|(o, c)| (o.as_bytes(), c.as_bytes()));
    let mut i = 0usize;
    let mut cur = base;
    let mut quote: Option<u8> = None;
    let mut trace = Vec::new();
    let mut has_code = false;

    while i < bytes.len() {
        if *in_block_comment {
            if let Some((_, close_b)) = delims {
                if bytes[i..].starts_with(close_b) {
                    *in_block_comment = false;
                    i += close_b.len();
                    continue;
                }
            }
            i += 1;
            continue;
        }
        let b = bytes[i];
        if let Some(q) = quote {
            has_code = true;
            if style == CommentStyle::Powershell {
                if q == b'"' && b == b'`' {
                    i += 2;
                    continue;
                }
            } else if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        let is_line_comment = match style {
            CommentStyle::SlashStar => b == b'/' && bytes.get(i + 1) == Some(&b'/'),
            CommentStyle::Hash | CommentStyle::HashTriple | CommentStyle::Powershell => b == b'#',
            CommentStyle::SlashAndHash => {
                b == b'#' || (b == b'/' && bytes.get(i + 1) == Some(&b'/'))
            }
            CommentStyle::Sql | CommentStyle::Lua => b == b'-' && bytes.get(i + 1) == Some(&b'-'),
            CommentStyle::Css | CommentStyle::None => false,
        };
        if is_line_comment {
            break;
        }
        if let Some((open_b, _)) = delims {
            if bytes[i..].starts_with(open_b) {
                *in_block_comment = true;
                i += open_b.len();
                continue;
            }
        }
        if !b.is_ascii_whitespace() {
            has_code = true;
        }
        let opens_quote = if style == CommentStyle::Powershell {
            matches!(b, b'"' | b'\'')
        } else {
            matches!(b, b'"' | b'\'' | b'`')
        };
        if opens_quote {
            quote = Some(b);
        } else if b == b'{' {
            cur += 1;
            trace.push((i, cur));
        } else if b == b'}' {
            cur -= 1;
            trace.push((i, cur));
        }
        i += 1;
    }

    (trace, cur - base, has_code)
}

fn brace_depth_at(trace: &[(usize, i32)], base: i32, byte_pos: usize) -> i32 {
    let mut d = base;
    for &(off, depth) in trace {
        if off <= byte_pos {
            d = depth;
        } else {
            break;
        }
    }
    d
}

fn brace_min_depth_upto(trace: &[(usize, i32)], start_depth: i32, to_byte: usize) -> i32 {
    let mut min_d = start_depth;
    for &(off, depth) in trace {
        if off <= to_byte {
            min_d = min_d.min(depth);
        } else {
            break;
        }
    }
    min_d
}

fn brace_min_depth_between(
    trace: &[(usize, i32)],
    start_depth: i32,
    from_byte: usize,
    to_byte: usize,
) -> i32 {
    let mut min_d = start_depth;
    for &(off, depth) in trace {
        if off > from_byte && off <= to_byte {
            min_d = min_d.min(depth);
        }
    }
    min_d
}

// ---------- Lua long-bracket comment / string scanner & block tracer ----------

#[derive(Default, Clone, Copy)]
pub(crate) struct LuaScanState {
    long_eq: Option<usize>,
}

fn match_lua_long_open(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    if bytes.get(pos) != Some(&b'[') {
        return None;
    }
    let mut i = pos + 1;
    while bytes.get(i) == Some(&b'=') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'[') {
        Some((i - pos - 1, i + 1))
    } else {
        None
    }
}

fn match_lua_long_close(bytes: &[u8], pos: usize, eq_count: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b']') {
        return None;
    }
    let end = pos + 1 + eq_count;
    if bytes.get(end) != Some(&b']') {
        return None;
    }
    if bytes[pos + 1..end].iter().all(|&b| b == b'=') {
        Some(end + 1)
    } else {
        None
    }
}

/// Mask Lua comments (`--`, `--[=[...]=]`) and long strings (`[=[...]=]`)—and optionally short
/// quotes—with ASCII spaces of identical byte length so byte offsets match `line` 1:1.
pub(crate) fn mask_lua_line(
    line: &str,
    state: &mut LuaScanState,
    mask_short_strings: bool,
) -> String {
    let bytes = line.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        if let Some(eq) = state.long_eq {
            if let Some(next_i) = match_lua_long_close(bytes, i, eq) {
                for b in &mut out[i..next_i] {
                    *b = b' ';
                }
                state.long_eq = None;
                i = next_i;
            } else {
                out[i] = b' ';
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                if mask_short_strings {
                    out[i] = b' ';
                    out[i + 1] = b' ';
                }
                i += 2;
                continue;
            }
            let ch = bytes[i];
            if mask_short_strings {
                out[i] = b' ';
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            quote = Some(bytes[i]);
            if mask_short_strings {
                out[i] = b' ';
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            if let Some((eq, after_open)) = match_lua_long_open(bytes, i + 2) {
                for b in &mut out[i..after_open] {
                    *b = b' ';
                }
                state.long_eq = Some(eq);
                i = after_open;
                continue;
            }
            for b in &mut out[i..] {
                *b = b' ';
            }
            break;
        }
        if bytes[i] == b'[' {
            if let Some((eq, after_open)) = match_lua_long_open(bytes, i) {
                for b in &mut out[i..after_open] {
                    *b = b' ';
                }
                state.long_eq = Some(eq);
                i = after_open;
                continue;
            }
        }
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|_| " ".repeat(line.len()))
}

fn lua_block_trace(masked: &str, base: i32) -> Vec<(usize, i32)> {
    let bytes = masked.as_bytes();
    let mut trace = Vec::new();
    let mut cur = base;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &masked[start..i];
            let prev_non_ws = bytes[..start]
                .iter()
                .rev()
                .find(|&&c| !c.is_ascii_whitespace())
                .copied();
            if matches!(prev_non_ws, Some(b'.' | b':')) {
                continue;
            }
            match word {
                "function" | "then" | "do" | "repeat" => {
                    cur += 1;
                    trace.push((start, cur));
                }
                "elseif" => {
                    cur = (cur - 1).max(0);
                    trace.push((start, cur));
                }
                "else" => {
                    let closed = (cur - 1).max(0);
                    trace.push((start, closed));
                    trace.push((start, cur));
                }
                "end" | "until" => {
                    cur = (cur - 1).max(0);
                    trace.push((start, cur));
                }
                _ => {}
            }
        } else {
            i += 1;
        }
    }
    trace
}

// ---------- Declarative definition extraction ----------

pub(crate) fn extract_definitions(reg: &LangRegistry, lang_id: &str, text: &str) -> Vec<IndexedDef> {
    let Some(spec) = reg.spec(lang_id) else {
        return Vec::new();
    };
    match spec.scope_model {
        ScopeModel::Markdown => extract_markdown_defs(text),
        ScopeModel::Indent => extract_indent_defs(reg, spec, text),
        ScopeModel::LuaEnd => extract_lua_defs(reg, spec, text),
        ScopeModel::Brace | ScopeModel::Flat => extract_brace_or_flat_defs(reg, spec, text),
    }
}

fn extract_markdown_defs(text: &str) -> Vec<IndexedDef> {
    let md_head = &shared_regexes().md_head;
    let mut out = Vec::new();
    let mut fence = false;
    for (idx, line) in line_spans(text).into_iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if !fence {
            if let Some(c) = md_head.captures(line) {
                if let Some(m) = c.get(2) {
                    push_def(&mut out, idx + 1, line, m, "heading", None, true);
                }
            }
        }
    }
    out
}

fn extract_indent_defs(reg: &LangRegistry, spec: &LangSpec, text: &str) -> Vec<IndexedDef> {
    let mut out = Vec::new();
    let mut py_triple: Option<&'static str> = None;
    let mut scopes: Vec<(usize, String)> = Vec::new();

    for (idx, line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        let trimmed = line.trim();
        if let Some(delim) = py_triple {
            if line.contains(delim) {
                py_triple = None;
            }
            continue;
        }
        if spec.comment_style == CommentStyle::HashTriple {
            if trimmed.starts_with("\"\"\"") {
                if trimmed[3..].find("\"\"\"").is_none() {
                    py_triple = Some("\"\"\"");
                }
                continue;
            }
            if trimmed.starts_with("'''") {
                if trimmed[3..].find("'''").is_none() {
                    py_triple = Some("'''");
                }
                continue;
            }
        }
        if is_comment_line(spec.comment_style, trimmed) || is_import_line(reg, &spec.id, trimmed) {
            continue;
        }
        let indent = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum::<usize>();
        while let Some((top_ind, _)) = scopes.last() {
            if indent <= *top_ind {
                scopes.pop();
            } else {
                break;
            }
        }
        let container = scopes.last().map(|(_, n)| n.clone());
        for rule in &spec.rules {
            let Some(caps) = rule.re.captures(line) else {
                continue;
            };
            let Some(m) = caps.get(rule.name_group) else {
                continue;
            };
            let name = m.as_str();
            let policy = rule.export.as_ref().unwrap_or(&spec.default_export);
            let exported = eval_export(policy, trimmed, name);
            if !check_depth(
                rule.depth,
                indent as i32,
                container.is_some(),
                container.is_some(),
                exported,
            ) {
                continue;
            }
            let kind = eval_kind(rule, &caps, trimmed, container.is_some());
            if !rule.container_only {
                push_def(&mut out, ln, line, m, kind, container.clone(), exported);
            }
            if rule.opens_container {
                scopes.push((indent, name.to_string()));
            }
            break;
        }
    }
    out
}

fn extract_lua_defs(reg: &LangRegistry, spec: &LangSpec, text: &str) -> Vec<IndexedDef> {
    let r = shared_regexes();
    let mut out = Vec::new();
    let mut scan = LuaScanState::default();
    let mut block_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut table_scopes: Vec<(i32, Option<String>)> = Vec::new();

    for (idx, orig_line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        let mut scan_for_blocks = scan;
        let code_line = mask_lua_line(orig_line, &mut scan, false);
        let block_line = mask_lua_line(orig_line, &mut scan_for_blocks, true);
        let trimmed = code_line.trim();
        let b_delta = raw_brace_delta(&block_line);
        let b_trace = lua_block_trace(&block_line, block_depth);
        let pre_block = block_depth;
        let pre_brace = brace_depth;

        while table_scopes.last().is_some_and(|(d, _)| pre_brace < *d) {
            table_scopes.pop();
        }

        if !trimmed.is_empty() && !is_import_line(reg, &spec.id, trimmed) {
            if let Some(c) = r.lua_colon_fn.captures(&code_line) {
                if let (Some(cont), Some(m)) = (c.get(1), c.get(2)) {
                    push_def(
                        &mut out,
                        ln,
                        orig_line,
                        m,
                        "method",
                        Some(cont.as_str().to_string()),
                        true,
                    );
                }
            } else if let Some(c) = r.lua_dot_fn.captures(&code_line) {
                if let (Some(cont), Some(m)) = (c.get(1), c.get(2)) {
                    push_def(
                        &mut out,
                        ln,
                        orig_line,
                        m,
                        "function",
                        Some(cont.as_str().to_string()),
                        true,
                    );
                }
            } else if let Some(c) = r.lua_plain_fn.captures(&code_line) {
                let is_local = trimmed.starts_with("local ");
                if pre_block == 0 || !is_local {
                    if let Some(m) = c.get(1) {
                        push_def(&mut out, ln, orig_line, m, "function", None, !is_local);
                    }
                }
            } else if let Some(c) = r.lua_dot_assign_fn.captures(&code_line) {
                if let (Some(cont), Some(m)) = (c.get(1), c.get(2)) {
                    push_def(
                        &mut out,
                        ln,
                        orig_line,
                        m,
                        "function",
                        Some(cont.as_str().to_string()),
                        true,
                    );
                }
            } else if pre_block == 0 && pre_brace == 0 {
                if let Some(c) = r.lua_var_assign_fn.captures(&code_line) {
                    if let Some(m) = c.get(1) {
                        let is_local = trimmed.starts_with("local ");
                        push_def(&mut out, ln, orig_line, m, "function", None, !is_local);
                    }
                } else if let Some(c) = r.lua_table_open.captures(&code_line) {
                    if let Some(m) = c.get(1) {
                        let is_local = trimmed.starts_with("local ");
                        push_def(&mut out, ln, orig_line, m, "const", None, !is_local);
                        if b_delta > 0 {
                            table_scopes.push((pre_brace + 1, Some(m.as_str().to_string())));
                        }
                    }
                } else if r.lua_return_table.is_match(&code_line) {
                    if b_delta > 0 {
                        table_scopes.push((pre_brace + 1, None));
                    }
                } else if let Some(c) = r.lua_dot_const.captures(&code_line) {
                    if let (Some(cont), Some(m)) = (c.get(1), c.get(2)) {
                        push_def(
                            &mut out,
                            ln,
                            orig_line,
                            m,
                            "const",
                            Some(cont.as_str().to_string()),
                            true,
                        );
                    }
                } else if let Some(c) = r.lua_local_var.captures(&code_line) {
                    if let Some(m) = c.get(1) {
                        push_def(&mut out, ln, orig_line, m, "const", None, false);
                    }
                } else if let Some(c) = r.lua_global_var.captures(&code_line) {
                    if let Some(m) = c.get(1) {
                        push_def(&mut out, ln, orig_line, m, "const", None, true);
                    }
                }
            } else if pre_block == 0 && pre_brace == 1 {
                if let Some((_, tbl_name)) = table_scopes.last() {
                    if let Some(c) = r.lua_table_field_fn.captures(&code_line) {
                        if let Some(m) = c.get(1) {
                            push_def(
                                &mut out,
                                ln,
                                orig_line,
                                m,
                                "function",
                                tbl_name.clone(),
                                true,
                            );
                        }
                    } else if let Some(c) = r.lua_table_field_val.captures(&code_line) {
                        if let Some(m) = c.get(1) {
                            push_def(&mut out, ln, orig_line, m, "const", tbl_name.clone(), true);
                        }
                    }
                }
            }
        }

        block_depth = b_trace.last().map_or(block_depth, |&(_, d)| d);
        brace_depth = (brace_depth + b_delta).max(0);
        while table_scopes.last().is_some_and(|(d, _)| brace_depth < *d) {
            table_scopes.pop();
        }
    }
    out
}

fn is_comment_line(style: CommentStyle, trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return true;
    }
    match style {
        CommentStyle::SlashStar => trimmed.starts_with("//") || trimmed.starts_with('*'),
        CommentStyle::Hash | CommentStyle::HashTriple => trimmed.starts_with('#'),
        CommentStyle::SlashAndHash => {
            trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*')
        }
        CommentStyle::Sql => trimmed.starts_with("--") || trimmed.starts_with('*'),
        CommentStyle::Powershell => trimmed.starts_with('#'),
        CommentStyle::Css => trimmed.starts_with('*'),
        CommentStyle::Lua => trimmed.starts_with("--"),
        CommentStyle::None => false,
    }
}

fn block_comment_delims(style: CommentStyle) -> Option<(&'static str, &'static str)> {
    match style {
        CommentStyle::SlashStar
        | CommentStyle::SlashAndHash
        | CommentStyle::Sql
        | CommentStyle::Css => Some(("/*", "*/")),
        CommentStyle::Powershell => Some(("<#", "#>")),
        _ => None,
    }
}

fn extract_brace_or_flat_defs(reg: &LangRegistry, spec: &LangSpec, text: &str) -> Vec<IndexedDef> {
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let mut depth: i32 = 0;
    let mut brace_scopes: Vec<(i32, String)> = Vec::new();
    let track_braces = spec.scope_model == ScopeModel::Brace;

    for (idx, line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        let trimmed = line.trim();
        let was_in_block = in_block_comment;
        let (_, raw_delta, has_code) =
            scan_brace_line(line, spec.comment_style, &mut in_block_comment, depth);
        let delta = if track_braces { raw_delta } else { 0 };

        if was_in_block || !has_code || is_comment_line(spec.comment_style, trimmed) {
            if track_braces && delta != 0 {
                depth += delta;
                while brace_scopes.last().is_some_and(|(d, _)| depth < *d) {
                    brace_scopes.pop();
                }
            }
            continue;
        }

        let pre_depth = depth;
        if track_braces {
            while brace_scopes.last().is_some_and(|(d, _)| pre_depth < *d) {
                brace_scopes.pop();
            }
        }
        let container = brace_scopes.last().map(|(_, n)| n.clone());

        if !is_import_line(reg, &spec.id, trimmed) {
            for rule in &spec.rules {
                let Some(caps) = rule.re.captures(line) else {
                    continue;
                };
                let Some(m) = caps.get(rule.name_group) else {
                    continue;
                };
                let name = m.as_str();
                if is_control_kw(name) {
                    continue;
                }
                let eff_container = rule
                    .container_group
                    .and_then(|g| caps.get(g).map(|cm| cm.as_str().to_string()))
                    .or_else(|| container.clone());
                let policy = rule.export.as_ref().unwrap_or(&spec.default_export);
                let exported = eval_export(policy, trimmed, name);
                let is_direct_member = brace_scopes.last().is_some_and(|(d, _)| pre_depth == *d);
                if !check_depth(
                    rule.depth,
                    pre_depth,
                    eff_container.is_some(),
                    is_direct_member,
                    exported,
                ) {
                    continue;
                }
                let kind = eval_kind(rule, &caps, trimmed, eff_container.is_some());
                if !rule.container_only {
                    push_def(&mut out, ln, line, m, kind, eff_container, exported);
                }
                if track_braces && rule.opens_container && delta > 0 {
                    brace_scopes.push((pre_depth + 1, name.to_string()));
                }
                break;
            }
        }

        if track_braces {
            depth += delta;
            while brace_scopes.last().is_some_and(|(d, _)| depth < *d) {
                brace_scopes.pop();
            }
        }
    }
    out
}

// ---------- Enclosing container lookup (for `this.` / `self.` / `self:` resolution) ----------

pub(crate) fn find_enclosing_container(
    reg: &LangRegistry,
    lang_id: &str,
    text: &str,
    target_line: usize,
) -> Option<String> {
    let spec = reg.spec(lang_id)?;
    match spec.scope_model {
        ScopeModel::Indent => {
            let mut scopes: Vec<(usize, String)> = Vec::new();
            for (idx, line) in line_spans(text).into_iter().enumerate() {
                let ln = idx + 1;
                let trimmed = line.trim();
                if is_comment_line(spec.comment_style, trimmed) {
                    if ln >= target_line {
                        break;
                    }
                    continue;
                }
                let indent = line
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .map(|c| if c == '\t' { 4 } else { 1 })
                    .sum::<usize>();
                while let Some((top, _)) = scopes.last() {
                    if indent <= *top {
                        scopes.pop();
                    } else {
                        break;
                    }
                }
                if ln >= target_line {
                    break;
                }
                for rule in &spec.rules {
                    if rule.opens_container {
                        if let Some(m) = rule.re.captures(line).and_then(|c| c.get(rule.name_group)) {
                            scopes.push((indent, m.as_str().to_string()));
                            break;
                        }
                    }
                }
            }
            scopes.last().map(|(_, n)| n.clone())
        }
        ScopeModel::LuaEnd => {
            let r = shared_regexes();
            let mut scan = LuaScanState::default();
            let mut depth = 0i32;
            let mut scopes: Vec<(i32, String)> = Vec::new();
            for (idx, orig_line) in line_spans(text).into_iter().enumerate() {
                let ln = idx + 1;
                while scopes.last().is_some_and(|(d, _)| depth < *d) {
                    scopes.pop();
                }
                if ln == target_line {
                    return scopes.last().map(|(_, n)| n.clone());
                }
                let mut scan_b = scan;
                let code_line = mask_lua_line(orig_line, &mut scan, false);
                let block_line = mask_lua_line(orig_line, &mut scan_b, true);
                let pre = depth;
                let trace = lua_block_trace(&block_line, pre);
                let after = trace.last().map_or(pre, |&(_, d)| d);
                if after > pre {
                    if let Some(c) = r
                        .lua_colon_fn
                        .captures(&code_line)
                        .or_else(|| r.lua_dot_fn.captures(&code_line))
                        .or_else(|| r.lua_dot_assign_fn.captures(&code_line))
                    {
                        if let Some(cont) = c.get(1) {
                            scopes.push((pre + 1, cont.as_str().to_string()));
                        }
                    }
                }
                depth = after;
            }
            None
        }
        ScopeModel::Brace => {
            let mut depth = 0i32;
            let mut in_block_comment = false;
            let mut scopes: Vec<(i32, String)> = Vec::new();
            for (idx, line) in line_spans(text).into_iter().enumerate() {
                let ln = idx + 1;
                while scopes.last().is_some_and(|(d, _)| depth < *d) {
                    scopes.pop();
                }
                if ln == target_line {
                    return scopes.last().map(|(_, n)| n.clone());
                }
                let trimmed = line.trim();
                let was_in_block = in_block_comment;
                let (_, delta, has_code) =
                    scan_brace_line(line, spec.comment_style, &mut in_block_comment, depth);
                let pre = depth;
                if !was_in_block
                    && has_code
                    && delta > 0
                    && !is_comment_line(spec.comment_style, trimmed)
                {
                    for rule in &spec.rules {
                        if !rule.opens_container {
                            continue;
                        }
                        if let Some(caps) = rule.re.captures(line) {
                            if let Some(m) = caps.get(rule.name_group) {
                                scopes.push((pre + 1, m.as_str().to_string()));
                                break;
                            }
                        }
                    }
                }
                depth += delta;
            }
            None
        }
        ScopeModel::Markdown | ScopeModel::Flat => None,
    }
}

// ---------- Lexical local-binding resolution ----------

fn collect_pattern_defs(
    line: &str,
    ln: usize,
    seg_start: usize,
    seg_end: usize,
    symbol: &str,
    out: &mut Vec<(usize, usize, IndexedDef)>,
) {
    if seg_start >= seg_end || seg_end > line.len() {
        return;
    }
    let slice = &line[seg_start..seg_end];
    if !contains_whole_word(slice, symbol) {
        return;
    }
    let bytes = line.as_bytes();
    let mut i = seg_start;
    let mut quote: Option<u8> = None;
    let mut obj_depth = 0usize;
    let mut seq_depth = 0usize;
    let mut skip_default_depth: Option<usize> = None;
    let mut expect_rust_type = false;

    while i < seg_end {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            quote = Some(b);
            i += 1;
            continue;
        }
        let cur_depth = obj_depth + seq_depth;
        if let Some(sd) = skip_default_depth {
            match b {
                b'{' | b'[' | b'(' => seq_depth += 1,
                b'}' | b']' | b')' => {
                    if cur_depth <= sd {
                        skip_default_depth = None;
                        if b == b'{' || b == b'}' {
                            obj_depth = obj_depth.saturating_sub(1);
                        } else {
                            seq_depth = seq_depth.saturating_sub(1);
                        }
                    } else {
                        seq_depth = seq_depth.saturating_sub(1);
                    }
                }
                b',' if cur_depth == sd => skip_default_depth = None,
                b';' => break,
                _ => {}
            }
            i += 1;
            continue;
        }
        if expect_rust_type {
            match b {
                b'=' => {
                    expect_rust_type = false;
                    skip_default_depth = Some(cur_depth);
                }
                b';' => break,
                _ => {}
            }
            i += 1;
            continue;
        }

        match b {
            b'{' => obj_depth += 1,
            b'}' => obj_depth = obj_depth.saturating_sub(1),
            b'[' | b'(' => seq_depth += 1,
            b']' | b')' => seq_depth = seq_depth.saturating_sub(1),
            b'=' => skip_default_depth = Some(cur_depth),
            b':' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    break;
                }
                if cur_depth == 0 {
                    expect_rust_type = true;
                }
            }
            b';' => break,
            _ if b.is_ascii_alphabetic() || b == b'_' || b == b'$' => {
                let start = i;
                while i < seg_end {
                    let ch = line[i..].chars().next().unwrap();
                    if super::is_word_char(ch) {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let word = &line[start..i];
                if word == symbol {
                    let rest = line[i..seg_end].trim_start();
                    let is_prop_key =
                        obj_depth > 0 && rest.starts_with(':') && !rest.starts_with("::");
                    if !is_prop_key
                        && !matches!(
                            word,
                            "mut" | "ref" | "box" | "const" | "let" | "var" | "type" | "final" | "late"
                        )
                    {
                        out.push((
                            start,
                            i,
                            IndexedDef {
                                name: word.to_string(),
                                kind: "const",
                                line: ln,
                                col: utf16_col(line, start),
                                len: utf16_len(word),
                                container: None,
                                exported: false,
                                preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                            },
                        ));
                    }
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
}

fn collect_param_defs(
    line: &str,
    ln: usize,
    params_start: usize,
    params_end: usize,
    lang_id: &str,
    symbol: &str,
    out: &mut Vec<(usize, usize, IndexedDef)>,
) {
    if params_start >= params_end || params_end > line.len() {
        return;
    }
    let seg = &line[params_start..params_end];
    if !contains_whole_word(seg, symbol) {
        return;
    }
    let bytes = line.as_bytes();
    let mut part_start = params_start;
    let mut i = params_start;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut angle = 0i32;
    let mut quote: Option<u8> = None;
    let mut slices = Vec::new();
    while i < params_end {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'(' => paren += 1,
            b')' => paren = (paren - 1).max(0),
            b'[' => bracket += 1,
            b']' => bracket = (bracket - 1).max(0),
            b'{' => brace += 1,
            b'}' => brace = (brace - 1).max(0),
            b'<' => angle += 1,
            b'>' => angle = (angle - 1).max(0),
            b',' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                slices.push((part_start, i));
                part_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    slices.push((part_start, params_end));

    for (ps, pe) in slices {
        let p = &line[ps..pe];
        if !contains_whole_word(p, symbol) {
            continue;
        }
        let mut s = ps;
        while s < pe && bytes[s].is_ascii_whitespace() {
            s += 1;
        }
        if s >= pe {
            continue;
        }
        loop {
            let cur = &line[s..pe];
            if cur.starts_with("...") {
                s += 3;
            } else if let Some(kw) = [
                "mut ",
                "ref ",
                "public ",
                "private ",
                "protected ",
                "readonly ",
                "val ",
                "var ",
                "final ",
                "required ",
                "inout ",
                "comptime ",
            ]
            .iter()
            .find(|k| cur.starts_with(*k))
            {
                s += kw.len();
            } else {
                break;
            }
            while s < pe && bytes[s].is_ascii_whitespace() {
                s += 1;
            }
        }
        if s >= pe {
            continue;
        }
        if matches!(bytes[s], b'{' | b'[' | b'(') {
            if lang_id == LANG_DART && matches!(bytes[s], b'{' | b'[') {
                // Dart `{...}` / `[...]` in parameter lists wrap named/optional parameters,
                // not JS/TS destructuring patterns.
                let close_ch = if bytes[s] == b'{' { b'}' } else { b']' };
                let trimmed = line[s..pe].trim_end();
                let inner_start = s + 1;
                let inner_end = if trimmed.as_bytes().last() == Some(&close_ch) {
                    s + trimmed.len() - 1
                } else {
                    pe
                };
                collect_param_defs(line, ln, inner_start, inner_end, lang_id, symbol, out);
            } else {
                collect_pattern_defs(line, ln, s, pe, symbol, out);
            }
            continue;
        }
        if lang_id == LANG_SWIFT {
            let head_end = line[s..pe].find([':', '=']).map_or(pe, |rel| s + rel);
            let head = line[s..head_end].trim_end();
            let (name_slice, name_start) = match head.rsplit_once(char::is_whitespace) {
                Some((_, last)) => {
                    let off = head.len() - last.len();
                    (last, s + off)
                }
                None => (head, s),
            };
            if name_slice == symbol {
                out.push((
                    name_start,
                    name_start + name_slice.len(),
                    IndexedDef {
                        name: symbol.to_string(),
                        kind: "const",
                        line: ln,
                        col: utf16_col(line, name_start),
                        len: utf16_len(symbol),
                        container: None,
                        exported: false,
                        preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                    },
                ));
            }
        } else if lang_id == LANG_DART {
            let head_end = line[s..pe].find('=').map_or(pe, |rel| s + rel);
            let head = line[s..head_end].trim_end();
            let candidate = head
                .rsplit_once(char::is_whitespace)
                .map_or(head, |(_, last)| last);
            let candidate = candidate
                .strip_prefix("this.")
                .or_else(|| candidate.strip_prefix("super."))
                .unwrap_or(candidate);
            if candidate == symbol {
                let off = head.len() - candidate.len();
                let name_start = s + off;
                out.push((
                    name_start,
                    name_start + candidate.len(),
                    IndexedDef {
                        name: symbol.to_string(),
                        kind: "const",
                        line: ln,
                        col: utf16_col(line, name_start),
                        len: utf16_len(symbol),
                        container: None,
                        exported: false,
                        preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                    },
                ));
            }
        } else if matches!(
            lang_id,
            LANG_JSTS | LANG_RUST | LANG_PYTHON | LANG_ZIG | LANG_LUA
        ) || (lang_id == LANG_JVM && line[s..pe].contains(':'))
        {
            let head_end = line[s..pe].find([':', '=']).map_or(pe, |rel| s + rel);
            let head = line[s..head_end].trim_end();
            if head == symbol {
                out.push((
                    s,
                    s + head.len(),
                    IndexedDef {
                        name: symbol.to_string(),
                        kind: "const",
                        line: ln,
                        col: utf16_col(line, s),
                        len: utf16_len(symbol),
                        container: None,
                        exported: false,
                        preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                    },
                ));
            }
        } else if lang_id == LANG_GO {
            let trimmed = line[s..pe].trim();
            if trimmed == symbol && pe < params_end {
                out.push((
                    s,
                    s + trimmed.len(),
                    IndexedDef {
                        name: symbol.to_string(),
                        kind: "const",
                        line: ln,
                        col: utf16_col(line, s),
                        len: utf16_len(symbol),
                        container: None,
                        exported: false,
                        preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                    },
                ));
            } else if let Some((first, rest)) = trimmed.split_once(char::is_whitespace) {
                if first == symbol && !rest.trim().is_empty() {
                    out.push((
                        s,
                        s + first.len(),
                        IndexedDef {
                            name: symbol.to_string(),
                            kind: "const",
                            line: ln,
                            col: utf16_col(line, s),
                            len: utf16_len(symbol),
                            container: None,
                            exported: false,
                            preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                        },
                    ));
                }
            }
        }
    }
}

pub(crate) fn resolve_visible_local_bindings(
    reg: &LangRegistry,
    lang_id: &str,
    text: &str,
    symbol: &str,
    target_line: usize,
    target_col: usize,
) -> Vec<(usize, IndexedDef)> {
    if symbol.is_empty() || target_line == 0 {
        return Vec::new();
    }
    let Some(spec) = reg.spec(lang_id) else {
        return Vec::new();
    };
    match spec.scope_model {
        ScopeModel::Indent if lang_id == LANG_PYTHON => {
            resolve_python_locals(text, symbol, target_line, target_col)
        }
        ScopeModel::LuaEnd => resolve_lua_locals(reg, lang_id, text, symbol, target_line, target_col),
        ScopeModel::Brace
            if matches!(
                lang_id,
                LANG_JSTS
                    | LANG_RUST
                    | LANG_GO
                    | LANG_SWIFT
                    | LANG_DART
                    | LANG_ZIG
                    | LANG_JVM
                    | LANG_CSTYLE
                    | LANG_PHP
            ) =>
        {
            resolve_brace_locals(reg, lang_id, text, symbol, target_line, target_col)
        }
        _ => Vec::new(),
    }
}

fn resolve_python_locals(
    text: &str,
    symbol: &str,
    target_line: usize,
    target_col: usize,
) -> Vec<(usize, IndexedDef)> {
    let esc = regex::escape(symbol);
    let assign_re = Regex::new(&format!(r"^\s*({esc})\s*(?::[^=]+)?=")).ok();
    let def_re = Regex::new(r"^\s*(?:async\s+)?def\s+[A-Za-z_]\w*\s*\(([^)]*)\)").ok();
    let as_re = Regex::new(&format!(r"\bas\s+({esc})\b")).ok();
    let for_re = Regex::new(&format!(
        r"^\s*(?:async\s+)?for\s+(?:[A-Za-z_][\w,\s]*\b)?({esc})\b.*\bin\b"
    ))
    .ok();
    let mut active: Vec<(usize, IndexedDef)> = Vec::new();
    let mut py_triple: Option<&'static str> = None;

    for (idx, line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        if ln > target_line {
            break;
        }
        let trimmed = line.trim();
        if let Some(delim) = py_triple {
            if line.contains(delim) {
                py_triple = None;
            }
            continue;
        }
        if trimmed.starts_with("\"\"\"") {
            if trimmed[3..].find("\"\"\"").is_none() {
                py_triple = Some("\"\"\"");
            }
            continue;
        }
        if trimmed.starts_with("'''") {
            if trimmed[3..].find("'''").is_none() {
                py_triple = Some("'''");
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum::<usize>();
        let is_header = trimmed.starts_with("def ")
            || trimmed.starts_with("async def ")
            || trimmed.starts_with("class ");
        active.retain(|(ind, _)| if is_header { *ind < indent } else { *ind <= indent });

        let col_limit = if ln == target_line {
            target_col
        } else {
            usize::MAX
        };
        if let Some(c) = def_re.as_ref().and_then(|r| r.captures(line)) {
            if let Some(m) = c.get(1) {
                let mut pdefs = Vec::new();
                collect_param_defs(line, ln, m.start(), m.end(), LANG_PYTHON, symbol, &mut pdefs);
                for (_, _, d) in pdefs {
                    if d.col <= col_limit {
                        active.push((indent + 1, d));
                    }
                }
            }
        }
        if ln < target_line || col_limit > 0 {
            if let Some(c) = assign_re.as_ref().and_then(|r| r.captures(line)) {
                if let Some(m) = c.get(1) {
                    if !line[m.end()..].trim_start().starts_with("==") {
                        let col = utf16_col(line, m.start());
                        if col <= col_limit {
                            active.push((
                                indent,
                                IndexedDef {
                                    name: symbol.to_string(),
                                    kind: "const",
                                    line: ln,
                                    col,
                                    len: utf16_len(symbol),
                                    container: None,
                                    exported: false,
                                    preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                                },
                            ));
                        }
                    }
                }
            }
            for re in [for_re.as_ref(), as_re.as_ref()].into_iter().flatten() {
                if let Some(c) = re.captures(line) {
                    if let Some(m) = c.get(1) {
                        let col = utf16_col(line, m.start());
                        if col <= col_limit {
                            active.push((
                                indent + 1,
                                IndexedDef {
                                    name: symbol.to_string(),
                                    kind: "const",
                                    line: ln,
                                    col,
                                    len: utf16_len(symbol),
                                    container: None,
                                    exported: false,
                                    preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                                },
                            ));
                        }
                    }
                }
            }
        }
    }
    active.sort_by(|a, b| (b.0, b.1.line, b.1.col).cmp(&(a.0, a.1.line, a.1.col)));
    active
}

fn collect_lua_ident_list(
    orig_line: &str,
    masked: &str,
    ln: usize,
    seg_start: usize,
    seg_end: usize,
    symbol: &str,
    out: &mut Vec<(usize, usize, IndexedDef)>,
) {
    if seg_start >= seg_end || seg_end > masked.len() {
        return;
    }
    let slice = &masked[seg_start..seg_end];
    if !contains_whole_word(slice, symbol) {
        return;
    }
    let mut part_start = seg_start;
    for part in slice.split(',') {
        let part_end = part_start + part.len();
        let before_attr = part.split('<').next().unwrap_or(part);
        let trimmed = before_attr.trim();
        if trimmed == symbol {
            let lead = before_attr.len() - before_attr.trim_start().len();
            let s = part_start + lead;
            out.push((
                s,
                s + symbol.len(),
                IndexedDef {
                    name: symbol.to_string(),
                    kind: "const",
                    line: ln,
                    col: utf16_col(orig_line, s),
                    len: utf16_len(symbol),
                    container: None,
                    exported: false,
                    preview: trunc_chars(orig_line, MAX_PREVIEW_CHARS),
                },
            ));
        }
        part_start = part_end + 1;
    }
}

fn resolve_lua_locals(
    reg: &LangRegistry,
    lang_id: &str,
    text: &str,
    symbol: &str,
    target_line: usize,
    target_col: usize,
) -> Vec<(usize, IndexedDef)> {
    let fn_re = Regex::new(r"\bfunction\b(?:[^(]*)\(([^)]*)\)").unwrap();
    let local_fn_re = Regex::new(r"\blocal\s+function\s+([A-Za-z_]\w*)\s*\(").unwrap();
    let local_var_re = Regex::new(r"\blocal\s+").unwrap();
    let for_in_re = Regex::new(r"\bfor\s+([^=\n]+?)\s+in\b").unwrap();
    let for_num_re = Regex::new(r"\bfor\s+([A-Za-z_]\w*)\s*=").unwrap();

    struct ActiveLocal {
        scope: i32,
        def: IndexedDef,
    }
    let mut active: Vec<ActiveLocal> = Vec::new();
    let mut scan = LuaScanState::default();
    let mut depth = 0i32;

    for (idx, orig_line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        if ln > target_line {
            break;
        }
        let mut scan_b = scan;
        let code_line = mask_lua_line(orig_line, &mut scan, false);
        let masked = mask_lua_line(orig_line, &mut scan_b, true);
        let trimmed = code_line.trim();
        let base = depth;
        let trace = lua_block_trace(&masked, base);
        let line_limit_byte = if ln == target_line {
            utf16_col_to_byte(orig_line, target_col)
        } else {
            orig_line.len()
        };

        let mut line_candidates: Vec<(i32, usize, IndexedDef)> = Vec::new();
        if !trimmed.is_empty()
            && !is_import_line(reg, lang_id, trimmed)
            && contains_whole_word(&masked, symbol)
        {
            for c in local_fn_re.captures_iter(&masked) {
                if let Some(m) = c.get(1) {
                    if m.as_str() == symbol {
                        let d_at = brace_depth_at(&trace, base, c.get(0).unwrap().start());
                        line_candidates.push((
                            d_at,
                            m.end(),
                            IndexedDef {
                                name: symbol.to_string(),
                                kind: "function",
                                line: ln,
                                col: utf16_col(orig_line, m.start()),
                                len: utf16_len(symbol),
                                container: None,
                                exported: false,
                                preview: trunc_chars(orig_line, MAX_PREVIEW_CHARS),
                            },
                        ));
                    }
                }
            }

            for c in fn_re.captures_iter(&masked) {
                if let Some(m) = c.get(1) {
                    let mut pdefs = Vec::new();
                    collect_lua_ident_list(
                        orig_line,
                        &masked,
                        ln,
                        m.start(),
                        m.end(),
                        symbol,
                        &mut pdefs,
                    );
                    let fn_start = c.get(0).unwrap().start();
                    let body_depth = trace
                        .iter()
                        .find(|&&(off, _)| off >= fn_start)
                        .map_or(base + 1, |&(_, d)| d);
                    for (_, pe, d) in pdefs {
                        line_candidates.push((body_depth, pe, d));
                    }
                }
            }

            for m in local_var_re.find_iter(&masked) {
                let rest = &masked[m.end()..];
                if rest.trim_start().starts_with("function")
                    && rest
                        .trim_start()
                        .as_bytes()
                        .get("function".len())
                        .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
                {
                    continue;
                }
                let lhs_end = rest.find(['=', ';']).map_or(masked.len(), |r| m.end() + r);
                let mut ldefs = Vec::new();
                collect_lua_ident_list(orig_line, &masked, ln, m.end(), lhs_end, symbol, &mut ldefs);
                for (ds, de, d) in ldefs {
                    let d_at = brace_depth_at(&trace, base, ds);
                    line_candidates.push((d_at, de, d));
                }
            }

            for c in for_in_re.captures_iter(&masked) {
                if let Some(m) = c.get(1) {
                    let mut fdefs = Vec::new();
                    collect_lua_ident_list(
                        orig_line,
                        &masked,
                        ln,
                        m.start(),
                        m.end(),
                        symbol,
                        &mut fdefs,
                    );
                    if let Some(&(off, bdepth)) = trace.iter().find(|&&(off, _)| off >= m.end()) {
                        for (_, _, d) in fdefs {
                            line_candidates.push((bdepth, off, d));
                        }
                    }
                }
            }

            for c in for_num_re.captures_iter(&masked) {
                if let Some(m) = c.get(1) {
                    if m.as_str() == symbol {
                        if let Some(&(off, bdepth)) = trace.iter().find(|&&(off, _)| off >= m.end()) {
                            line_candidates.push((
                                bdepth,
                                off,
                                IndexedDef {
                                    name: symbol.to_string(),
                                    kind: "const",
                                    line: ln,
                                    col: utf16_col(orig_line, m.start()),
                                    len: utf16_len(symbol),
                                    container: None,
                                    exported: false,
                                    preview: trunc_chars(orig_line, MAX_PREVIEW_CHARS),
                                },
                            ));
                        }
                    }
                }
            }
        }

        let min_existing = brace_min_depth_upto(&trace, base, line_limit_byte);
        active.retain(|b| b.scope <= min_existing);

        for (bind_scope, anchor_byte, def) in line_candidates {
            if ln == target_line && def.col > target_col {
                continue;
            }
            let min_after =
                brace_min_depth_between(&trace, bind_scope, anchor_byte, line_limit_byte);
            if min_after >= bind_scope {
                active.push(ActiveLocal {
                    scope: bind_scope,
                    def,
                });
            }
        }

        depth = brace_depth_at(&trace, base, line_limit_byte);
    }

    active.sort_by(|a, b| (b.scope, b.def.line, b.def.col).cmp(&(a.scope, a.def.line, a.def.col)));
    active
        .into_iter()
        .map(|b| (b.scope.max(0) as usize, b.def))
        .collect()
}

fn is_dart_decl_kw(ident: &str) -> bool {
    matches!(
        ident,
        "in" | "is"
            | "as"
            | "new"
            | "const"
            | "final"
            | "var"
            | "late"
            | "void"
            | "null"
            | "true"
            | "false"
            | "return"
            | "class"
            | "enum"
            | "mixin"
            | "extends"
            | "implements"
            | "with"
            | "throw"
            | "rethrow"
            | "await"
            | "yield"
    )
}

/// Extract only the bound variable identifier from a Dart local declaration LHS
/// (e.g. `MyType x`, `List<User> items`, `Map<String, int>? cache`, `x`) so leading
/// type annotations are never misclassified as local bindings.
fn collect_dart_decl_def(
    line: &str,
    ln: usize,
    seg_start: usize,
    seg_end: usize,
    symbol: &str,
    out: &mut Vec<(usize, usize, IndexedDef)>,
) {
    if seg_start >= seg_end || seg_end > line.len() {
        return;
    }
    let slice = line[seg_start..seg_end].trim_end();
    if slice.is_empty() || !contains_whole_word(slice, symbol) {
        return;
    }
    let bytes = slice.as_bytes();
    let end = bytes.len();
    let mut start = end;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    if start == end || bytes[start].is_ascii_digit() {
        return;
    }
    if start > 0 && !bytes[start - 1].is_ascii_whitespace() {
        return;
    }
    let ident = &slice[start..end];
    if ident == symbol && !is_dart_decl_kw(ident) {
        let abs_start = seg_start + start;
        let abs_end = seg_start + end;
        out.push((
            abs_start,
            abs_end,
            IndexedDef {
                name: symbol.to_string(),
                kind: "const",
                line: ln,
                col: utf16_col(line, abs_start),
                len: utf16_len(symbol),
                container: None,
                exported: false,
                preview: trunc_chars(line, MAX_PREVIEW_CHARS),
            },
        ));
    }
}

fn resolve_brace_locals(
    reg: &LangRegistry,
    lang_id: &str,
    text: &str,
    symbol: &str,
    target_line: usize,
    target_col: usize,
) -> Vec<(usize, IndexedDef)> {
    let esc = regex::escape(symbol);
    let comment_style = reg
        .spec(lang_id)
        .map_or(CommentStyle::SlashStar, |s| s.comment_style);
    let js_fn_re = Regex::new(
        r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)",
    )
    .ok();
    let rs_fn_re = Regex::new(
        r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+"[^"]*"\s+)?fn\s+([A-Za-z_]\w*)"#,
    )
    .ok();
    let single_arrow_re = Regex::new(&format!(r"\b({esc})\s*=>")).ok();
    let catch_re = Regex::new(&format!(r"\bcatch\s*\(\s*({esc})\b")).ok();
    let rs_iflet_re = Regex::new(r"\b(?:if|while)\s+let\s+[^=]+=\s*[^;{]+\{").ok();
    let rs_for_re = Regex::new(r"\bfor\s+(.+?)\s+in\b").ok();
    let js_decl_re = Regex::new(r"\b(?:const|let|var)\s+").ok();
    let rs_let_re = Regex::new(r"\blet\s+").ok();
    let swift_decl_re = Regex::new(r"\b(?:let|var)\s+").ok();
    let zig_decl_re = Regex::new(r"\b(?:const|var)\s+").ok();
    let dart_decl_re = Regex::new(r"\b(?:late\s+)?(?:final|const|var)\s+|\blate\s+").ok();
    let dart_for_in_re = Regex::new(r"\bin\b").ok();
    let dart_fn_paren_re = Regex::new(
        r"^\s*(?:(?:static|external|factory|const|final)\s+)*(?:[A-Za-z_][\w<>?,\s]*\s+)?(?:get\s+|set\s+)?([A-Za-z_]\w*)\s*(?:<[^>]*>)?\s*\(([^;]*)\)\s*(?:async\*?|sync\*)?\s*(?:\{|=>)",
    )
    .ok();
    let go_short_re = Regex::new(r"([A-Za-z_]\w*(?:\s*,\s*[A-Za-z_]\w*)*)\s*:=").ok();
    let fn_paren_re = Regex::new(
        r"(?:function\s*(?:\*?\s*[A-Za-z_$][\w$]*)?|\bfn\s+[A-Za-z_]\w*(?:<[^>]*>)?|\bfunc\s*(?:\([^)]*\))?\s*(?:[A-Za-z_]\w*)?(?:\[[^\]]*\]|<[^>]*>)?)\s*\(([^)]*)\)",
    )
    .ok();
    let js_arrow_paren_re = Regex::new(r"\(([^)]*)\)\s*(?::[^=>{;]+)?=>").ok();
    let js_method_paren_re = Regex::new(
        r"^\s+(?:(?:public|private|protected|static|async|override|readonly|get|set)\s+)*([A-Za-z_$][\w$]*)\s*(?:<[^>]*>)?\s*\(([^)]*)\)\s*(?::[^{;]+)?\{",
    )
    .ok();

    struct ActiveLocal {
        scope: i32,
        def: IndexedDef,
    }
    let mut active: Vec<ActiveLocal> = Vec::new();
    let mut in_block_comment = false;
    let mut depth = 0i32;

    for (idx, line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        if ln > target_line {
            break;
        }
        let trimmed = line.trim();
        let base = depth;
        let was_in_block = in_block_comment;
        let (trace, _, has_code) =
            scan_brace_line(line, comment_style, &mut in_block_comment, base);
        let line_limit_byte = if ln == target_line {
            utf16_col_to_byte(line, target_col)
        } else {
            line.len()
        };
        if was_in_block
            || !has_code
            || is_comment_line(comment_style, trimmed)
            || is_import_line(reg, lang_id, trimmed)
        {
            let min_d = brace_min_depth_upto(&trace, base, line_limit_byte);
            active.retain(|b| b.scope <= min_d);
            depth = brace_depth_at(&trace, base, line_limit_byte);
            continue;
        }

        let mut line_candidates: Vec<(i32, usize, IndexedDef)> = Vec::new();
        if contains_whole_word(line, symbol) {
            let mut found_spans: Vec<(usize, usize, IndexedDef)> = Vec::new();

            let nested_fn_match = match lang_id {
                LANG_JSTS => js_fn_re
                    .as_ref()
                    .and_then(|r| r.captures(line))
                    .and_then(|c| c.get(1)),
                LANG_RUST => rs_fn_re
                    .as_ref()
                    .and_then(|r| r.captures(line))
                    .and_then(|c| c.get(1)),
                _ => None,
            };
            if let Some(m) = nested_fn_match {
                let d_at = brace_depth_at(&trace, base, m.start());
                if d_at > 0 && m.as_str() == symbol {
                    line_candidates.push((
                        d_at,
                        m.end(),
                        IndexedDef {
                            name: symbol.to_string(),
                            kind: "function",
                            line: ln,
                            col: utf16_col(line, m.start()),
                            len: utf16_len(symbol),
                            container: None,
                            exported: false,
                            preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                        },
                    ));
                }
            }

            if let Some(c) = fn_paren_re.as_ref().and_then(|re| re.captures(line)) {
                if let Some(m) = c.get(1) {
                    collect_param_defs(line, ln, m.start(), m.end(), lang_id, symbol, &mut found_spans);
                }
            }
            if lang_id == LANG_JSTS {
                if let Some(c) = js_arrow_paren_re.as_ref().and_then(|re| re.captures(line)) {
                    if let Some(m) = c.get(1) {
                        collect_param_defs(
                            line,
                            ln,
                            m.start(),
                            m.end(),
                            lang_id,
                            symbol,
                            &mut found_spans,
                        );
                    }
                }
                if let Some(c) = js_method_paren_re.as_ref().and_then(|re| re.captures(line)) {
                    if let Some(m) = c.get(2) {
                        collect_param_defs(
                            line,
                            ln,
                            m.start(),
                            m.end(),
                            lang_id,
                            symbol,
                            &mut found_spans,
                        );
                    }
                }
                if let Some(c) = single_arrow_re.as_ref().and_then(|re| re.captures(line)) {
                    if let Some(m) = c.get(1) {
                        found_spans.push((
                            m.start(),
                            m.end(),
                            IndexedDef {
                                name: symbol.to_string(),
                                kind: "const",
                                line: ln,
                                col: utf16_col(line, m.start()),
                                len: utf16_len(symbol),
                                container: None,
                                exported: false,
                                preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                            },
                        ));
                    }
                }
            } else if lang_id == LANG_DART {
                if let Some(c) = dart_fn_paren_re.as_ref().and_then(|re| re.captures(line)) {
                    let fn_name = c.get(1).map_or("", |m| m.as_str());
                    if !is_control_kw(fn_name) {
                        if let Some(m) = c.get(2) {
                            collect_param_defs(
                                line,
                                ln,
                                m.start(),
                                m.end(),
                                lang_id,
                                symbol,
                                &mut found_spans,
                            );
                        }
                    }
                }
            }
            for (_, pe, d) in found_spans.drain(..) {
                let end_depth = brace_depth_at(&trace, base, line.len());
                if end_depth == base && (lang_id == LANG_JSTS || lang_id == LANG_DART) {
                    if let Some(rel_arrow) = line[pe..].find("=>") {
                        let arrow_end = pe + rel_arrow + 2;
                        if line[arrow_end..].trim_start().starts_with('{') {
                            if let Some(&(off, bdepth)) = trace
                                .iter()
                                .find(|&&(off, bdepth)| off >= arrow_end && bdepth > base)
                            {
                                line_candidates.push((bdepth, off, d));
                            }
                        } else if ln == target_line {
                            // Anchor past `=>` so braces in named/destructured parameter lists
                            // (`{int b = 0}`, `{ x }`) are not mistaken for a body block or
                            // allowed to prune the binding before the RHS expression.
                            let arrow_depth = brace_depth_at(&trace, base, arrow_end);
                            if d.col <= target_col
                                && brace_min_depth_between(
                                    &trace,
                                    arrow_depth,
                                    arrow_end,
                                    line_limit_byte,
                                ) >= arrow_depth
                            {
                                line_candidates.push((arrow_depth.max(1), line_limit_byte, d));
                            }
                        }
                        continue;
                    }
                }
                let body_brace = if end_depth > base {
                    trace
                        .iter()
                        .rfind(|&&(off, bdepth)| off >= pe && bdepth == end_depth)
                        .or_else(|| trace.iter().find(|&&(off, bdepth)| off >= pe && bdepth > base))
                        .copied()
                } else {
                    trace
                        .iter()
                        .rfind(|&&(off, bdepth)| off >= pe && bdepth > base)
                        .copied()
                };
                if let Some((off, bdepth)) = body_brace {
                    line_candidates.push((bdepth, off, d));
                }
            }

            if let Some(c) = catch_re.as_ref().and_then(|re| re.captures(line)) {
                if let Some(m) = c.get(1) {
                    if let Some(&(off, bdepth)) = trace.iter().find(|&&(off, _)| off >= m.end()) {
                        line_candidates.push((
                            bdepth,
                            off,
                            IndexedDef {
                                name: symbol.to_string(),
                                kind: "const",
                                line: ln,
                                col: utf16_col(line, m.start()),
                                len: utf16_len(symbol),
                                container: None,
                                exported: false,
                                preview: trunc_chars(line, MAX_PREVIEW_CHARS),
                            },
                        ));
                    }
                }
            }

            match lang_id {
                LANG_JSTS => {
                    if let Some(re) = js_decl_re.as_ref() {
                        for m in re.find_iter(line) {
                            let is_for_head = line[..m.start()].trim_end().ends_with('(')
                                && line[..m.start()].contains("for");
                            let end_lhs = line[m.end()..]
                                .find(['=', ';'])
                                .map_or(line.len(), |r| m.end() + r);
                            let mut lhs_defs = Vec::new();
                            collect_pattern_defs(
                                line,
                                ln,
                                m.start(),
                                end_lhs.max(m.end()),
                                symbol,
                                &mut lhs_defs,
                            );
                            for (ds, de, d) in lhs_defs {
                                if is_for_head {
                                    if let Some(&(off, bdepth)) =
                                        trace.iter().find(|&&(off, _)| off >= de)
                                    {
                                        line_candidates.push((bdepth, off, d));
                                        continue;
                                    }
                                }
                                line_candidates.push((brace_depth_at(&trace, base, ds), de, d));
                            }
                        }
                    }
                }
                LANG_RUST => {
                    if let Some(re) = rs_let_re.as_ref() {
                        for m in re.find_iter(line) {
                            let is_ctrl =
                                rs_iflet_re.as_ref().is_some_and(|ir| ir.is_match(line));
                            let end_lhs = line[m.end()..]
                                .find(['=', ';'])
                                .map_or(line.len(), |r| m.end() + r);
                            let mut lhs_defs = Vec::new();
                            collect_pattern_defs(line, ln, m.end(), end_lhs, symbol, &mut lhs_defs);
                            for (ds, de, d) in lhs_defs {
                                if is_ctrl {
                                    if let Some(&(off, bdepth)) =
                                        trace.iter().find(|&&(off, _)| off >= de)
                                    {
                                        line_candidates.push((bdepth, off, d));
                                        continue;
                                    }
                                }
                                line_candidates.push((brace_depth_at(&trace, base, ds), de, d));
                            }
                        }
                    }
                    if let Some(c) = rs_for_re.as_ref().and_then(|re| re.captures(line)) {
                        if let Some(m) = c.get(1) {
                            let mut lhs_defs = Vec::new();
                            collect_pattern_defs(
                                line,
                                ln,
                                m.start(),
                                m.end(),
                                symbol,
                                &mut lhs_defs,
                            );
                            for (_, de, d) in lhs_defs {
                                if let Some(&(off, bdepth)) =
                                    trace.iter().find(|&&(off, _)| off >= de)
                                {
                                    line_candidates.push((bdepth, off, d));
                                }
                            }
                        }
                    }
                }
                LANG_SWIFT => {
                    if let Some(re) = swift_decl_re.as_ref() {
                        for m in re.find_iter(line) {
                            let is_ctrl =
                                rs_iflet_re.as_ref().is_some_and(|ir| ir.is_match(line));
                            let end_lhs = line[m.end()..]
                                .find(['=', ';'])
                                .map_or(line.len(), |r| m.end() + r);
                            let mut lhs_defs = Vec::new();
                            collect_pattern_defs(line, ln, m.end(), end_lhs, symbol, &mut lhs_defs);
                            for (ds, de, d) in lhs_defs {
                                if is_ctrl {
                                    if let Some(&(off, bdepth)) =
                                        trace.iter().find(|&&(off, _)| off >= de)
                                    {
                                        line_candidates.push((bdepth, off, d));
                                        continue;
                                    }
                                }
                                line_candidates.push((brace_depth_at(&trace, base, ds), de, d));
                            }
                        }
                    }
                    if let Some(c) = rs_for_re.as_ref().and_then(|re| re.captures(line)) {
                        if let Some(m) = c.get(1) {
                            let mut lhs_defs = Vec::new();
                            collect_pattern_defs(
                                line,
                                ln,
                                m.start(),
                                m.end(),
                                symbol,
                                &mut lhs_defs,
                            );
                            for (_, de, d) in lhs_defs {
                                if let Some(&(off, bdepth)) =
                                    trace.iter().find(|&&(off, _)| off >= de)
                                {
                                    line_candidates.push((bdepth, off, d));
                                }
                            }
                        }
                    }
                }
                LANG_ZIG => {
                    if let Some(re) = zig_decl_re.as_ref() {
                        for m in re.find_iter(line) {
                            let end_lhs = line[m.end()..]
                                .find(['=', ';'])
                                .map_or(line.len(), |r| m.end() + r);
                            let mut lhs_defs = Vec::new();
                            collect_pattern_defs(line, ln, m.end(), end_lhs, symbol, &mut lhs_defs);
                            for (ds, de, d) in lhs_defs {
                                line_candidates.push((brace_depth_at(&trace, base, ds), de, d));
                            }
                        }
                    }
                }
                LANG_DART => {
                    if let Some(re) = dart_decl_re.as_ref() {
                        for m in re.find_iter(line) {
                            let before = line[..m.start()].trim_end();
                            let is_for_head = before.ends_with('(') && before.contains("for");
                            let is_stmt_start = before.is_empty()
                                || before.ends_with(';')
                                || before.ends_with('{')
                                || before.ends_with('}');
                            if !is_stmt_start && !is_for_head {
                                continue;
                            }
                            let rest = &line[m.end()..];
                            let mut end_rel = rest.find(['=', ';']).unwrap_or(rest.len());
                            if is_for_head {
                                if let Some(rp) = rest.find(')') {
                                    end_rel = end_rel.min(rp);
                                }
                                if let Some(in_m) =
                                    dart_for_in_re.as_ref().and_then(|ir| ir.find(&rest[..end_rel]))
                                {
                                    end_rel = end_rel.min(in_m.start());
                                }
                            }
                            let end_lhs = m.end() + end_rel;
                            let mut lhs_defs = Vec::new();
                            collect_dart_decl_def(line, ln, m.end(), end_lhs, symbol, &mut lhs_defs);
                            for (ds, de, d) in lhs_defs {
                                if is_for_head {
                                    if let Some(&(off, bdepth)) =
                                        trace.iter().find(|&&(off, _)| off >= de)
                                    {
                                        line_candidates.push((bdepth, off, d));
                                        continue;
                                    }
                                }
                                line_candidates.push((brace_depth_at(&trace, base, ds), de, d));
                            }
                        }
                    }
                }
                LANG_GO => {
                    if let Some(re) = go_short_re.as_ref() {
                        for c in re.captures_iter(line) {
                            if let Some(m) = c.get(1) {
                                let is_for = line[..m.start()].trim_start().starts_with("for ");
                                let mut lhs_defs = Vec::new();
                                collect_pattern_defs(
                                    line,
                                    ln,
                                    m.start(),
                                    m.end(),
                                    symbol,
                                    &mut lhs_defs,
                                );
                                for (ds, de, d) in lhs_defs {
                                    if is_for {
                                        if let Some(&(off, bdepth)) =
                                            trace.iter().find(|&&(off, _)| off >= de)
                                        {
                                            line_candidates.push((bdepth, off, d));
                                            continue;
                                        }
                                    }
                                    line_candidates.push((brace_depth_at(&trace, base, ds), de, d));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let min_existing = brace_min_depth_upto(&trace, base, line_limit_byte);
        active.retain(|b| b.scope <= min_existing);

        for (bind_scope, anchor_byte, def) in line_candidates {
            if ln == target_line && def.col > target_col {
                continue;
            }
            let min_after =
                brace_min_depth_between(&trace, bind_scope, anchor_byte, line_limit_byte);
            if min_after >= bind_scope {
                active.push(ActiveLocal {
                    scope: bind_scope,
                    def,
                });
            }
        }

        depth = brace_depth_at(&trace, base, line_limit_byte);
    }

    active.sort_by(|a, b| (b.scope, b.def.line, b.def.col).cmp(&(a.scope, a.def.line, a.def.col)));
    active
        .into_iter()
        .map(|b| (b.scope.max(0) as usize, b.def))
        .collect()
}
