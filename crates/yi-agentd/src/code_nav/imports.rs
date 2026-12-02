//! Path, module specifier, tsconfig alias, and per-language + config-driven import tracking.

use super::langs::{
    extract_definitions, mask_lua_line, CommentStyle, LangRegistry, LangSpec, LuaScanState,
    LANG_JSTS,
};
use super::{
    canon_clean, canonical_contained_path, is_safe_rel, line_spans, mtime_ms, norm_cmp,
    norm_slashes, read_contained_text_file, shared_dir_depth, trunc_chars, utf16_col, IndexedDef,
    MAX_PREVIEW_CHARS,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static TSCONFIG_CACHE: Mutex<Option<HashMap<String, CachedTsConfig>>> = Mutex::new(None);

#[derive(Clone)]
struct CachedTsConfig {
    mtime: i64,
    base_url: PathBuf,
    paths: Vec<(String, Vec<String>)>,
}

pub(crate) fn parse_path_and_line(raw: &str) -> (String, usize, usize) {
    let s = raw
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`' | '<' | '>'));
    // Find last path separator so Windows `C:\foo` drive colon is never mistaken for a line number.
    let last_sep = s.rfind(['/', '\\']);
    let tail_start = last_sep.map_or(0, |i| i + 1);
    let tail = &s[tail_start..];
    let parts: Vec<&str> = tail.split(':').collect();
    if parts.len() >= 3 {
        if let (Ok(line), Ok(col)) = (
            parts[parts.len() - 2].parse::<usize>(),
            parts[parts.len() - 1].parse::<usize>(),
        ) {
            let prefix_len =
                s.len() - parts[parts.len() - 2].len() - parts[parts.len() - 1].len() - 2;
            return (
                s[..prefix_len].to_string(),
                line.max(1),
                col.saturating_sub(1),
            );
        }
    }
    if parts.len() >= 2 {
        if let Ok(line) = parts[parts.len() - 1].parse::<usize>() {
            let prefix_len = s.len() - parts[parts.len() - 1].len() - 1;
            return (s[..prefix_len].to_string(), line.max(1), 0);
        }
    }
    (s.to_string(), 1, 0)
}

fn strip_jsonc(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_str = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                i += 1;
                out.push(chars[i]);
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    let re = Regex::new(r",(\s*[}\]])").unwrap();
    re.replace_all(&out, "$1").into_owned()
}

fn load_tsconfig(root_dir: &Path, from_rel: &str) -> Option<CachedTsConfig> {
    let root_canon = canon_clean(root_dir).unwrap_or_else(|| root_dir.to_path_buf());
    let mut dir = if from_rel.is_empty() {
        root_canon.clone()
    } else {
        let p = root_canon.join(from_rel);
        p.parent().unwrap_or(&root_canon).to_path_buf()
    };
    let mut found: Option<PathBuf> = None;
    loop {
        if !dir.starts_with(&root_canon) {
            break;
        }
        for name in ["tsconfig.json", "jsconfig.json"] {
            let cand = dir.join(name);
            if let Some((canon, _)) = canonical_contained_path(&root_canon, &cand) {
                found = Some(canon);
                break;
            }
        }
        if found.is_some()
            || norm_cmp(&dir.display().to_string()) == norm_cmp(&root_canon.display().to_string())
        {
            break;
        }
        if !dir.pop() {
            break;
        }
    }
    let cfg_path = found?;
    let key = norm_cmp(&cfg_path.display().to_string());
    let mt = std::fs::metadata(&cfg_path)
        .ok()
        .map(|m| mtime_ms(&m))
        .unwrap_or(0);
    {
        let g = TSCONFIG_CACHE.lock().unwrap();
        if let Some(map) = g.as_ref() {
            if let Some(c) = map.get(&key) {
                if c.mtime == mt {
                    return Some(c.clone());
                }
            }
        }
    }
    let raw = read_contained_text_file(&root_canon, &cfg_path)?;
    let val: Value = serde_json::from_str(&strip_jsonc(&raw)).ok()?;
    let co = &val["compilerOptions"];
    let cfg_dir = cfg_path.parent().unwrap_or(&root_canon);
    let base_url = match co["baseUrl"].as_str() {
        Some(b) if !b.is_empty() => cfg_dir.join(b),
        _ => cfg_dir.to_path_buf(),
    };
    let mut paths = Vec::new();
    if let Some(obj) = co["paths"].as_object() {
        for (pat, arr) in obj {
            if let Some(list) = arr.as_array() {
                let targets: Vec<String> = list
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if !targets.is_empty() {
                    paths.push((pat.clone(), targets));
                }
            }
        }
    }
    let parsed = CachedTsConfig {
        mtime: mt,
        base_url,
        paths,
    };
    let mut g = TSCONFIG_CACHE.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    map.insert(key, parsed.clone());
    Some(parsed)
}

fn probe_js_file(base: &Path) -> Option<PathBuf> {
    if base.is_file() {
        return Some(base.to_path_buf());
    }
    let base_str = base.to_string_lossy();
    if let Some(stem) = base_str.strip_suffix(".js") {
        for ext in [".ts", ".tsx", ".mts", ".js", ".jsx"] {
            let cand = PathBuf::from(format!("{stem}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for suffix in [
        ".ts",
        ".tsx",
        ".mts",
        ".cts",
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        ".d.ts",
        ".json",
        "/index.ts",
        "/index.tsx",
        "/index.mts",
        "/index.js",
        "/index.jsx",
    ] {
        let cand = PathBuf::from(format!("{base_str}{suffix}"));
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn check_contained_file(root_canon: &Path, candidate: &Path) -> Option<String> {
    canonical_contained_path(root_canon, candidate).map(|(_, rel)| rel)
}

fn suffix_match_workspace(
    root_canon: &Path,
    from_rel: &str,
    rel_query: &str,
    all_files: &[String],
) -> Option<String> {
    let norm_q = norm_slashes(rel_query)
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string();
    if !is_safe_rel(&norm_q) {
        return None;
    }
    for cand in all_files.iter().filter(|f| norm_cmp(f) == norm_cmp(&norm_q)) {
        if let Some(rel) = check_contained_file(root_canon, &root_canon.join(cand)) {
            return Some(rel);
        }
    }
    let suffix = format!("/{norm_q}");
    let suffix_cmp = norm_cmp(&suffix);
    let mut matches: Vec<&String> = all_files
        .iter()
        .filter(|f| norm_cmp(f).ends_with(&suffix_cmp))
        .collect();
    matches.sort_by(|a, b| {
        shared_dir_depth(b, from_rel)
            .cmp(&shared_dir_depth(a, from_rel))
            .then_with(|| a.len().cmp(&b.len()))
            .then_with(|| a.cmp(b))
    });
    for best in matches {
        if let Some(rel) = check_contained_file(root_canon, &root_canon.join(best)) {
            return Some(rel);
        }
    }
    None
}

/// Resolve a dot-separated module specifier (such as Lua's `a.b.c` -> `a/b/c.lua` / `a/b/c/init.lua`)
/// using the language spec's configured `moduleExtensions`.
fn resolve_dot_module(
    root_canon: &Path,
    from_rel: &str,
    from_dir: &Path,
    spec: &str,
    module_extensions: &[String],
    all_files: &[String],
) -> Option<String> {
    let clean = spec
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`' | '<' | '>'));
    if clean.is_empty() {
        return None;
    }
    let has_known_ext = module_extensions
        .iter()
        .any(|ext| !ext.contains('/') && clean.to_ascii_lowercase().ends_with(ext.as_str()));
    let candidates: Vec<String> = if has_known_ext {
        vec![norm_slashes(clean)]
    } else if clean.starts_with("./") || clean.starts_with("../") {
        let base = norm_slashes(clean);
        module_extensions
            .iter()
            .map(|ext| format!("{base}{ext}"))
            .collect()
    } else {
        let slash = if clean.contains('/') || clean.contains('\\') {
            norm_slashes(clean)
        } else {
            clean.replace('.', "/")
        };
        let trimmed = slash.trim_start_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        module_extensions
            .iter()
            .map(|ext| format!("{trimmed}{ext}"))
            .collect()
    };

    for cand in &candidates {
        if let Some(rel) = check_contained_file(root_canon, &from_dir.join(cand)) {
            return Some(rel);
        }
        if let Some(rel) = check_contained_file(root_canon, &root_canon.join(cand)) {
            return Some(rel);
        }
    }
    for cand in &candidates {
        if let Some(rel) = suffix_match_workspace(root_canon, from_rel, cand, all_files) {
            return Some(rel);
        }
    }
    None
}

fn rust_module_dir(root_dir: &Path, from_rel: &str) -> (PathBuf, bool) {
    let from_dir = if from_rel.is_empty() {
        root_dir.to_path_buf()
    } else {
        root_dir
            .join(from_rel)
            .parent()
            .unwrap_or(root_dir)
            .to_path_buf()
    };
    let stem = Path::new(from_rel)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let parent_name = from_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let is_dir_root = stem.is_empty()
        || matches!(stem, "lib" | "main" | "mod")
        || matches!(parent_name, "bin" | "tests" | "examples" | "benches");
    if is_dir_root {
        (from_dir, true)
    } else {
        (from_dir.join(stem), false)
    }
}

pub(crate) fn resolve_import_specifier(
    reg: &LangRegistry,
    root_dir: &Path,
    from_rel: &str,
    spec: &str,
    all_files: &[String],
) -> Option<String> {
    let root_canon = canon_clean(root_dir).unwrap_or_else(|| root_dir.to_path_buf());
    let clean = spec
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '`' | '<' | '>'));
    if clean.is_empty() {
        return None;
    }
    let from_dir = if from_rel.is_empty() {
        root_canon.clone()
    } else {
        root_canon
            .join(from_rel)
            .parent()
            .unwrap_or(&root_canon)
            .to_path_buf()
    };
    let from_lang_id = reg.lang_for_path(from_rel);
    let from_spec = reg.spec(&from_lang_id);

    // Rust `mod foo;`: probe only the source file's submodule directory (`src/a/foo.rs` or `src/a/foo/mod.rs` for `src/a.rs`).
    if let Some(mod_name) = clean.strip_prefix("mod:") {
        let (mod_dir, _) = rust_module_dir(&root_canon, from_rel);
        for c in [
            mod_dir.join(format!("{mod_name}.rs")),
            mod_dir.join(mod_name).join("mod.rs"),
        ] {
            if let Some(rel) = check_contained_file(&root_canon, &c) {
                return Some(rel);
            }
        }
        return None;
    }

    let (clean_path, _, _) = parse_path_and_line(clean);
    let clean = clean_path.as_str();

    // Dot-separated module resolution (e.g. Lua `a.b.c` -> `a/b/c.lua` or `a/b/c/init.lua`)
    if let Some(sp) = from_spec {
        if sp.dot_to_slash && !sp.module_extensions.is_empty() {
            if let Some(rel) = resolve_dot_module(
                &root_canon,
                from_rel,
                &from_dir,
                clean,
                &sp.module_extensions,
                all_files,
            ) {
                return Some(rel);
            }
        }
    } else if clean.ends_with(".lua") {
        let lua_exts = vec![".lua".to_string(), "/init.lua".to_string()];
        if let Some(rel) = resolve_dot_module(
            &root_canon,
            from_rel,
            &from_dir,
            clean,
            &lua_exts,
            all_files,
        ) {
            return Some(rel);
        }
    }

    // Dart `package:<pkg>/<path>.dart` resolution
    if let Some(rest) = clean.strip_prefix("package:") {
        if let Some((_, inner)) = rest.split_once('/') {
            for cand in [root_canon.join("lib").join(inner), root_canon.join(inner)] {
                if let Some(rel) = check_contained_file(&root_canon, &cand) {
                    return Some(rel);
                }
            }
            if let Some(rel) = suffix_match_workspace(&root_canon, from_rel, inner, all_files) {
                return Some(rel);
            }
        }
    }

    // Relative paths (`./...`, `../...`)
    if clean.starts_with("./") || clean.starts_with("../") || clean == "." || clean == ".." {
        let joined = from_dir.join(clean);
        if let Some(found) = probe_js_file(&joined) {
            if let Some(rel) = check_contained_file(&root_canon, &found) {
                return Some(rel);
            }
        }
        if let Some(sp) = from_spec {
            for ext in &sp.module_extensions {
                let cand = PathBuf::from(format!("{}{ext}", joined.to_string_lossy()));
                if let Some(rel) = check_contained_file(&root_canon, &cand) {
                    return Some(rel);
                }
            }
        }
        for ext in [".py", "/__init__.py", ".rs", "/mod.rs", ".lua", "/init.lua"] {
            let cand = PathBuf::from(format!("{}{ext}", joined.to_string_lossy()));
            if let Some(rel) = check_contained_file(&root_canon, &cand) {
                return Some(rel);
            }
        }
    }

    // tsconfig.json / jsconfig.json path aliases & baseUrl
    if let Some(cfg) = load_tsconfig(&root_canon, from_rel) {
        for (pat, targets) in &cfg.paths {
            if let Some(star) = pat.find('*') {
                let (pre, suf) = (&pat[..star], &pat[star + 1..]);
                if clean.starts_with(pre)
                    && clean.ends_with(suf)
                    && clean.len() >= pre.len() + suf.len()
                {
                    let captured = &clean[pre.len()..clean.len() - suf.len()];
                    for tgt in targets {
                        let replaced = tgt.replace('*', captured);
                        if let Some(found) = probe_js_file(&cfg.base_url.join(replaced)) {
                            if let Some(rel) = check_contained_file(&root_canon, &found) {
                                return Some(rel);
                            }
                        }
                    }
                }
            } else if pat == clean {
                for tgt in targets {
                    if let Some(found) = probe_js_file(&cfg.base_url.join(tgt)) {
                        if let Some(rel) = check_contained_file(&root_canon, &found) {
                            return Some(rel);
                        }
                    }
                }
            }
        }
        if let Some(found) = probe_js_file(&cfg.base_url.join(clean)) {
            if let Some(rel) = check_contained_file(&root_canon, &found) {
                return Some(rel);
            }
        }
    }

    // Direct workspace-relative file or probe
    let direct = root_canon.join(clean);
    if let Some(rel) = check_contained_file(&root_canon, &direct) {
        return Some(rel);
    }
    if let Some(found) = probe_js_file(&direct) {
        if let Some(rel) = check_contained_file(&root_canon, &found) {
            return Some(rel);
        }
    }
    let rel_from_dir = from_dir.join(clean);
    if let Some(rel) = check_contained_file(&root_canon, &rel_from_dir) {
        return Some(rel);
    }
    if let Some(found) = probe_js_file(&rel_from_dir) {
        if let Some(rel) = check_contained_file(&root_canon, &found) {
            return Some(rel);
        }
    }
    if let Some(sp) = from_spec {
        for ext in &sp.module_extensions {
            for base in [&rel_from_dir, &direct] {
                let cand = PathBuf::from(format!("{}{ext}", base.to_string_lossy()));
                if let Some(rel) = check_contained_file(&root_canon, &cand) {
                    return Some(rel);
                }
            }
        }
    }

    // Suffix match in workspace file list (re-verified through canonical containment check)
    if let Some(rel) = suffix_match_workspace(&root_canon, from_rel, clean, all_files) {
        return Some(rel);
    }
    if let Some(sp) = from_spec {
        for ext in &sp.module_extensions {
            let with_ext = format!("{clean}{ext}");
            if let Some(rel) = suffix_match_workspace(&root_canon, from_rel, &with_ext, all_files) {
                return Some(rel);
            }
        }
    }
    None
}

fn find_crate_src_dir(root_dir: &Path, from_rel: &str) -> PathBuf {
    let mut dir = if from_rel.is_empty() {
        root_dir.to_path_buf()
    } else {
        root_dir
            .join(from_rel)
            .parent()
            .unwrap_or(root_dir)
            .to_path_buf()
    };
    loop {
        if dir.join("Cargo.toml").is_file() {
            let src = dir.join("src");
            if src.is_dir() {
                return src;
            }
            return dir;
        }
        if norm_cmp(&dir.display().to_string()) == norm_cmp(&root_dir.display().to_string()) {
            break;
        }
        if !dir.pop() {
            break;
        }
    }
    let src = root_dir.join("src");
    if src.is_dir() {
        src
    } else {
        root_dir.to_path_buf()
    }
}

fn resolve_rust_mod_path(root_dir: &Path, from_rel: &str, segments: &[&str]) -> Option<String> {
    if segments.is_empty() {
        return None;
    }
    let root_canon = canon_clean(root_dir).unwrap_or_else(|| root_dir.to_path_buf());
    let (mod_dir, _) = rust_module_dir(&root_canon, from_rel);
    let mut from_super = false;
    let (base, rest): (PathBuf, &[&str]) = match segments[0] {
        "crate" => (find_crate_src_dir(&root_canon, from_rel), &segments[1..]),
        "self" => (mod_dir, &segments[1..]),
        "super" => {
            from_super = true;
            let mut d = mod_dir;
            let mut idx = 0;
            while idx < segments.len() && segments[idx] == "super" {
                d = d.parent().unwrap_or(&root_canon).to_path_buf();
                idx += 1;
            }
            (d, &segments[idx..])
        }
        _ => (mod_dir, segments),
    };
    if rest.is_empty() {
        for entry in ["lib.rs", "main.rs", "mod.rs"] {
            if let Some(r) = check_contained_file(&root_canon, &base.join(entry)) {
                return Some(r);
            }
        }
        if from_super
            && norm_cmp(&base.display().to_string()) != norm_cmp(&root_canon.display().to_string())
        {
            if let Some(r) = check_contained_file(&root_canon, &base.with_extension("rs")) {
                return Some(r);
            }
        }
        if segments[0] == "self" && !from_rel.is_empty() {
            if let Some(r) = check_contained_file(&root_canon, &root_canon.join(from_rel)) {
                return Some(r);
            }
        }
        return None;
    }
    let mut cur = base;
    for s in &rest[..rest.len().saturating_sub(1)] {
        cur.push(s);
    }
    let last = rest[rest.len() - 1];
    for cand in [cur.join(format!("{last}.rs")), cur.join(last).join("mod.rs")] {
        if let Some(r) = check_contained_file(&root_canon, &cand) {
            return Some(r);
        }
    }
    None
}

// ---------- JS/TS import & re-export tracking ----------

#[derive(Debug)]
pub(crate) struct ImportTarget {
    pub(crate) spec: String,
    pub(crate) imported_name: String,
    pub(crate) is_star: bool,
    pub(crate) is_default: bool,
}

pub(crate) fn find_js_import_for_symbol(
    text: &str,
    symbol: &str,
    container: Option<&str>,
) -> Vec<ImportTarget> {
    let mut out = Vec::new();
    let collapsed = collapse_js_imports(text);
    let named_re = Regex::new(
        r#"import\s+(?:type\s+)?(?:([A-Za-z_$][\w$]*)\s*,\s*)?\{([^}]+)\}\s*from\s*['"]([^'"]+)['"]"#,
    )
    .unwrap();
    let def_re =
        Regex::new(r#"import\s+(?:type\s+)?([A-Za-z_$][\w$]*)\s+from\s*['"]([^'"]+)['"]"#).unwrap();
    let ns_re =
        Regex::new(r#"import\s+\*\s+as\s+([A-Za-z_$][\w$]*)\s+from\s*['"]([^'"]+)['"]"#).unwrap();
    let req_destr_re =
        Regex::new(r#"(?:const|let|var)\s+\{([^}]+)\}\s*=\s*require\s*\(\s*['"]([^'"]+)['"]\s*\)"#)
            .unwrap();
    let req_def_re =
        Regex::new(r#"(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*=\s*require\s*\(\s*['"]([^'"]+)['"]\s*\)"#)
            .unwrap();

    for stmt in &collapsed {
        if let Some(c) = named_re.captures(stmt) {
            let spec = c[3].to_string();
            if let Some(def_local) = c.get(1) {
                if def_local.as_str() == symbol {
                    out.push(ImportTarget {
                        spec: spec.clone(),
                        imported_name: "default".into(),
                        is_star: false,
                        is_default: true,
                    });
                }
            }
            for item in c[2].split(',') {
                let item = item.trim().trim_start_matches("type ").trim();
                if item.is_empty() {
                    continue;
                }
                if let Some((orig, alias)) = item.split_once(" as ") {
                    if alias.trim() == symbol {
                        let orig_name = orig.trim();
                        out.push(ImportTarget {
                            spec: spec.clone(),
                            imported_name: orig_name.to_string(),
                            is_star: false,
                            is_default: orig_name == "default",
                        });
                    }
                } else if item == symbol {
                    out.push(ImportTarget {
                        spec: spec.clone(),
                        imported_name: symbol.to_string(),
                        is_star: false,
                        is_default: false,
                    });
                }
            }
        } else if let Some(c) = def_re.captures(stmt) {
            if &c[1] == symbol {
                out.push(ImportTarget {
                    spec: c[2].to_string(),
                    imported_name: "default".into(),
                    is_star: false,
                    is_default: true,
                });
            }
        } else if let Some(c) = ns_re.captures(stmt) {
            if container == Some(&c[1]) {
                out.push(ImportTarget {
                    spec: c[2].to_string(),
                    imported_name: symbol.to_string(),
                    is_star: true,
                    is_default: symbol == "default",
                });
            }
        } else if let Some(c) = req_destr_re.captures(stmt) {
            let spec = c[2].to_string();
            for item in c[1].split(',') {
                let item = item.trim();
                if let Some((orig, alias)) = item.split_once(':') {
                    if alias.trim() == symbol {
                        let orig_name = orig.trim();
                        out.push(ImportTarget {
                            spec: spec.clone(),
                            imported_name: orig_name.to_string(),
                            is_star: false,
                            is_default: orig_name == "default",
                        });
                    }
                } else if item == symbol {
                    out.push(ImportTarget {
                        spec: spec.clone(),
                        imported_name: symbol.to_string(),
                        is_star: false,
                        is_default: false,
                    });
                }
            }
        } else if let Some(c) = req_def_re.captures(stmt) {
            if &c[1] == symbol || container == Some(&c[1]) {
                out.push(ImportTarget {
                    spec: c[2].to_string(),
                    imported_name: symbol.to_string(),
                    is_star: false,
                    is_default: false,
                });
            }
        }
    }
    out
}

fn collapse_js_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut collecting = false;
    for raw in text.lines() {
        let t = raw.trim();
        if !collecting {
            if t.starts_with("import ")
                || ((t.starts_with("const ") || t.starts_with("let ") || t.starts_with("var "))
                    && t.contains("require("))
            {
                buf.clear();
                buf.push_str(t);
                if t.ends_with(';')
                    || t.contains(" from ")
                    || t.contains("require(") && t.ends_with(')')
                {
                    out.push(buf.clone());
                } else {
                    collecting = true;
                }
            }
        } else {
            buf.push(' ');
            buf.push_str(t);
            if t.ends_with(';') || t.contains(" from ") || buf.len() > 2048 {
                out.push(buf.clone());
                collecting = false;
            }
        }
    }
    out
}

fn read_js_target(
    root_canon: &Path,
    target_rel: &str,
    cur_rel: &str,
    cur_content: Option<&str>,
) -> Option<String> {
    if let Some(draft) = cur_content {
        if !cur_rel.is_empty() && norm_cmp(target_rel) == norm_cmp(cur_rel) {
            return Some(draft.to_string());
        }
    }
    read_contained_text_file(root_canon, &root_canon.join(target_rel))
}

#[allow(clippy::too_many_arguments)]
fn find_js_default_export(
    reg: &LangRegistry,
    root_canon: &Path,
    target_rel: &str,
    text: &str,
    defs: &[IndexedDef],
    cur_rel: &str,
    cur_content: Option<&str>,
    all_files: &[String],
    depth: u8,
) -> Option<(String, IndexedDef)> {
    let def_kw_re = Regex::new(r"^\s*export\s+(default)\b").unwrap();
    let def_ident_re =
        Regex::new(r"^\s*export\s+default\s+([A-Za-z_$][\w$]*)\s*(?:;.*|//.*|/\*.*)?$").unwrap();
    let local_as_def_re = Regex::new(r#"export\s+\{([^}]+)\}(?:\s*;|\s*$)"#).unwrap();

    for (idx, line) in line_spans(text).into_iter().enumerate() {
        let ln = idx + 1;
        let Some(kw) = def_kw_re.captures(line).and_then(|c| c.get(1)) else {
            continue;
        };
        if let Some(d) = defs.iter().find(|d| d.line == ln) {
            return Some((target_rel.to_string(), d.clone()));
        }
        if let Some(ident_m) = def_ident_re.captures(line).and_then(|c| c.get(1)) {
            let ident = ident_m.as_str();
            if !matches!(
                ident,
                "function"
                    | "class"
                    | "async"
                    | "abstract"
                    | "new"
                    | "true"
                    | "false"
                    | "null"
                    | "undefined"
                    | "typeof"
                    | "await"
            ) {
                if let Some(d) = defs.iter().find(|d| d.name == ident) {
                    return Some((target_rel.to_string(), d.clone()));
                }
                if depth > 0 {
                    for imp in find_js_import_for_symbol(text, ident, None) {
                        if let Some(next_rel) = resolve_import_specifier(
                            reg,
                            root_canon,
                            target_rel,
                            &imp.spec,
                            all_files,
                        ) {
                            if let Some(found) = resolve_js_reexport_chain(
                                reg,
                                root_canon,
                                &next_rel,
                                &imp.imported_name,
                                cur_rel,
                                cur_content,
                                all_files,
                                depth - 1,
                            ) {
                                return Some(found);
                            }
                        }
                    }
                }
            }
        }
        let kind = if line.contains("function") {
            "function"
        } else if line.contains("class") {
            "class"
        } else {
            "const"
        };
        return Some((
            target_rel.to_string(),
            IndexedDef {
                name: "default".into(),
                kind,
                line: ln,
                col: utf16_col(line, kw.start()),
                len: kw.as_str().len(),
                container: None,
                exported: true,
                preview: trunc_chars(line, MAX_PREVIEW_CHARS),
            },
        ));
    }

    for line in line_spans(text) {
        if line.contains(" from ") {
            continue;
        }
        if let Some(c) = local_as_def_re.captures(line) {
            for item in c[1].split(',') {
                let item = item.trim().trim_start_matches("type ").trim();
                if let Some((orig, alias)) = item.split_once(" as ") {
                    if alias.trim() == "default" {
                        let orig = orig.trim();
                        if let Some(d) = defs.iter().find(|d| d.name == orig) {
                            return Some((target_rel.to_string(), d.clone()));
                        }
                        if depth > 0 {
                            for imp in find_js_import_for_symbol(text, orig, None) {
                                if let Some(next_rel) = resolve_import_specifier(
                                    reg,
                                    root_canon,
                                    target_rel,
                                    &imp.spec,
                                    all_files,
                                ) {
                                    if let Some(found) = resolve_js_reexport_chain(
                                        reg,
                                        root_canon,
                                        &next_rel,
                                        &imp.imported_name,
                                        cur_rel,
                                        cur_content,
                                        all_files,
                                        depth - 1,
                                    ) {
                                        return Some(found);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_js_reexport_chain(
    reg: &LangRegistry,
    root_canon: &Path,
    target_rel: &str,
    sym: &str,
    cur_rel: &str,
    cur_content: Option<&str>,
    all_files: &[String],
    depth: u8,
) -> Option<(String, IndexedDef)> {
    let text = read_js_target(root_canon, target_rel, cur_rel, cur_content)?;
    let defs = extract_definitions(reg, LANG_JSTS, &text);
    if sym == "default" {
        if let Some(found) = find_js_default_export(
            reg,
            root_canon,
            target_rel,
            &text,
            &defs,
            cur_rel,
            cur_content,
            all_files,
            depth,
        ) {
            return Some(found);
        }
    } else if let Some(d) = defs.into_iter().find(|d| d.name == sym) {
        return Some((target_rel.to_string(), d));
    }
    if depth == 0 {
        return None;
    }
    let re_named =
        Regex::new(r#"export\s+(?:type\s+)?\{([^}]+)\}\s*from\s*['"]([^'"]+)['"]"#).unwrap();
    let re_star = Regex::new(r#"export\s+\*\s+from\s*['"]([^'"]+)['"]"#).unwrap();
    for c in re_named.captures_iter(&text) {
        let spec = &c[2];
        for item in c[1].split(',') {
            let item = item.trim().trim_start_matches("type ").trim();
            let orig = if let Some((o, a)) = item.split_once(" as ") {
                if a.trim() == sym {
                    Some(o.trim())
                } else {
                    None
                }
            } else if item == sym {
                Some(sym)
            } else {
                None
            };
            if let Some(orig_name) = orig {
                if let Some(next_rel) =
                    resolve_import_specifier(reg, root_canon, target_rel, spec, all_files)
                {
                    if let Some(found) = resolve_js_reexport_chain(
                        reg,
                        root_canon,
                        &next_rel,
                        orig_name,
                        cur_rel,
                        cur_content,
                        all_files,
                        depth - 1,
                    ) {
                        return Some(found);
                    }
                }
            }
        }
    }
    if sym != "default" {
        for c in re_star.captures_iter(&text) {
            if let Some(next_rel) =
                resolve_import_specifier(reg, root_canon, target_rel, &c[1], all_files)
            {
                if let Some(found) = resolve_js_reexport_chain(
                    reg,
                    root_canon,
                    &next_rel,
                    sym,
                    cur_rel,
                    cur_content,
                    all_files,
                    depth - 1,
                ) {
                    return Some(found);
                }
            }
        }
    }
    None
}

// ---------- Rust `use` tracking ----------

fn strip_rust_pub_prefix(stmt: &str) -> &str {
    let s = stmt.trim();
    let Some(rest) = s.strip_prefix("pub") else {
        return s;
    };
    let rest = rest.trim_start();
    if let Some(after_paren) = rest.strip_prefix('(') {
        if let Some(close) = after_paren.find(')') {
            return after_paren[close + 1..].trim_start();
        }
    }
    if rest.starts_with("use ") {
        rest
    } else {
        s
    }
}

pub(crate) fn find_rust_use_targets(
    root_dir: &Path,
    from_rel: &str,
    text: &str,
    symbol: &str,
    container: Option<&str>,
) -> Vec<(String, String)> {
    let mut targets = Vec::new();
    let mut stmts = Vec::new();
    let mut buf = String::new();
    let mut collecting = false;
    for raw in text.lines() {
        let t = raw.trim();
        if !collecting {
            if strip_rust_pub_prefix(t).starts_with("use ") {
                buf.clear();
                buf.push_str(t);
                if t.ends_with(';') {
                    stmts.push(buf.clone());
                } else {
                    collecting = true;
                }
            }
        } else {
            buf.push(' ');
            buf.push_str(t);
            if t.ends_with(';') || buf.len() > 2048 {
                stmts.push(buf.clone());
                collecting = false;
            }
        }
    }

    for stmt in stmts {
        let after_pub = strip_rust_pub_prefix(&stmt);
        let body = after_pub
            .strip_prefix("use ")
            .unwrap_or(after_pub)
            .trim_end_matches(';')
            .trim();
        if let Some(brace) = body.find('{') {
            let prefix = body[..brace].trim().trim_end_matches("::");
            let inner = body[brace + 1..].trim_end_matches('}');
            let prefix_segs: Vec<&str> = prefix.split("::").filter(|s| !s.is_empty()).collect();
            for part in inner.split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                let (orig, alias) = p
                    .split_once(" as ")
                    .map(|(a, b)| (a.trim(), b.trim()))
                    .unwrap_or((p, p.rsplit("::").next().unwrap_or(p)));
                if orig == "*" {
                    if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &prefix_segs) {
                        targets.push((r, symbol.to_string()));
                    }
                    continue;
                }
                let orig_segs: Vec<&str> = orig.split("::").filter(|s| !s.is_empty()).collect();
                if orig == "self" {
                    let mod_name = prefix_segs.last().copied().unwrap_or(symbol);
                    if alias == symbol || container == Some(alias) {
                        if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &prefix_segs) {
                            let target_sym = if container == Some(alias) {
                                symbol
                            } else {
                                mod_name
                            };
                            targets.push((r, target_sym.to_string()));
                        }
                        if alias == symbol && prefix_segs.len() >= 2 {
                            if let Some(r) = resolve_rust_mod_path(
                                root_dir,
                                from_rel,
                                &prefix_segs[..prefix_segs.len() - 1],
                            ) {
                                targets.push((r, mod_name.to_string()));
                            }
                        }
                    }
                    continue;
                }
                let mut full_segs = prefix_segs.clone();
                full_segs.extend_from_slice(&orig_segs);
                let Some(&orig_sym) = full_segs.last() else {
                    continue;
                };
                if alias == symbol {
                    if full_segs.len() >= 2 {
                        if let Some(r) = resolve_rust_mod_path(
                            root_dir,
                            from_rel,
                            &full_segs[..full_segs.len() - 1],
                        ) {
                            targets.push((r, orig_sym.to_string()));
                        }
                    }
                    if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &full_segs) {
                        targets.push((r, orig_sym.to_string()));
                    }
                } else if container == Some(alias) {
                    if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &full_segs) {
                        targets.push((r, symbol.to_string()));
                    } else if full_segs.len() >= 2 {
                        if let Some(r) = resolve_rust_mod_path(
                            root_dir,
                            from_rel,
                            &full_segs[..full_segs.len() - 1],
                        ) {
                            targets.push((r, symbol.to_string()));
                        }
                    }
                }
            }
        } else {
            let (path_part, alias) = body
                .split_once(" as ")
                .map(|(a, b)| (a.trim(), b.trim()))
                .unwrap_or((body, body.rsplit("::").next().unwrap_or(body)));
            let segs: Vec<&str> = path_part.split("::").filter(|s| !s.is_empty()).collect();
            if alias == "*" && segs.len() >= 2 {
                if let Some(r) =
                    resolve_rust_mod_path(root_dir, from_rel, &segs[..segs.len() - 1])
                {
                    targets.push((r, symbol.to_string()));
                }
            } else if alias == symbol && segs.len() >= 2 {
                let orig_sym = *segs.last().unwrap();
                if let Some(r) =
                    resolve_rust_mod_path(root_dir, from_rel, &segs[..segs.len() - 1])
                {
                    targets.push((r, orig_sym.to_string()));
                }
                if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &segs) {
                    targets.push((r, orig_sym.to_string()));
                }
            } else if container == Some(alias) {
                if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &segs) {
                    targets.push((r, symbol.to_string()));
                } else if segs.len() >= 2 {
                    if let Some(r) =
                        resolve_rust_mod_path(root_dir, from_rel, &segs[..segs.len() - 1])
                    {
                        targets.push((r, symbol.to_string()));
                    }
                }
            }
        }
    }
    if let Some(cont) = container {
        if let Some(r) = resolve_rust_mod_path(root_dir, from_rel, &[cont]) {
            targets.push((r, symbol.to_string()));
        }
    }
    targets
}

// ---------- Python import tracking ----------

pub(crate) fn find_py_import_targets(
    reg: &LangRegistry,
    root_dir: &Path,
    from_rel: &str,
    text: &str,
    symbol: &str,
    all_files: &[String],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let re = Regex::new(r"^\s*from\s+(\.{0,3}[A-Za-z0-9_.]*)\s+import\s+(.+)$").unwrap();
    for line in text.lines() {
        let Some(c) = re.captures(line) else {
            continue;
        };
        let mod_spec = &c[1];
        for item in c[2].split(',') {
            let item = item.trim();
            let (orig, alias) = item
                .split_once(" as ")
                .map(|(a, b)| (a.trim(), b.trim()))
                .unwrap_or((item, item));
            if alias != symbol {
                continue;
            }
            let dots = mod_spec.chars().take_while(|&ch| ch == '.').count();
            let rest = mod_spec[dots..].replace('.', "/");
            let spec = if dots > 0 {
                let ups = "../".repeat(dots.saturating_sub(1));
                let prefix = if ups.is_empty() {
                    "./".to_string()
                } else {
                    ups
                };
                format!("{prefix}{rest}")
            } else {
                rest
            };
            if let Some(rel) = resolve_import_specifier(reg, root_dir, from_rel, &spec, all_files) {
                out.push((rel, orig.to_string()));
            }
        }
    }
    out
}

// ---------- Lua `require` & config-driven declarative import tracking ----------

pub(crate) struct ModuleImportTarget {
    pub(crate) target_rel: String,
    /// `Some(sym)` looks up `sym` inside `target_rel`; `None` targets the module file itself.
    pub(crate) target_sym: Option<String>,
}

pub(crate) fn find_lua_import_targets(
    reg: &LangRegistry,
    root_dir: &Path,
    from_rel: &str,
    text: &str,
    symbol: &str,
    container: Option<&str>,
    all_files: &[String],
) -> Vec<ModuleImportTarget> {
    let mut out = Vec::new();
    let re = Regex::new(
        r#"^\s*(?:local\s+)?([A-Za-z_]\w*)\s*=\s*require\s*(?:\(\s*['"]([^'"]+)['"]\s*\)|['"]([^'"]+)['"])(?:\s*\.\s*([A-Za-z_]\w*))?"#,
    )
    .unwrap();
    let mut scan = LuaScanState::default();
    for line in line_spans(text) {
        let code = mask_lua_line(line, &mut scan, false);
        let Some(c) = re.captures(&code) else {
            continue;
        };
        let alias = &c[1];
        let spec = c
            .get(2)
            .or_else(|| c.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        let field = c.get(4).map(|m| m.as_str());
        if spec.is_empty() {
            continue;
        }
        if container == Some(alias) && field.is_none() {
            if let Some(rel) = resolve_import_specifier(reg, root_dir, from_rel, spec, all_files) {
                out.push(ModuleImportTarget {
                    target_rel: rel,
                    target_sym: Some(symbol.to_string()),
                });
            }
        } else if container.is_none() && alias == symbol {
            if let Some(rel) = resolve_import_specifier(reg, root_dir, from_rel, spec, all_files) {
                out.push(ModuleImportTarget {
                    target_rel: rel,
                    target_sym: field.map(str::to_string),
                });
            }
        }
    }
    out
}

/// Resolve import targets using a language spec's declarative `importPatterns` from `languages.json`
/// or `~/.yi-console/code-nav-langs.json` (drives Dart, Zig, Protobuf, and any user-added language).
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_declarative_import_targets(
    reg: &LangRegistry,
    spec: &LangSpec,
    root_dir: &Path,
    from_rel: &str,
    text: &str,
    symbol: &str,
    container: Option<&str>,
    all_files: &[String],
) -> Vec<ModuleImportTarget> {
    if spec.import_patterns.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut lua_scan = LuaScanState::default();
    let mask_lua = spec.comment_style == CommentStyle::Lua;

    for raw_line in line_spans(text) {
        let owned;
        let line: &str = if mask_lua {
            owned = mask_lua_line(raw_line, &mut lua_scan, false);
            &owned
        } else {
            raw_line
        };
        for ip in &spec.import_patterns {
            let Some(c) = ip.re.captures(line) else {
                continue;
            };
            let Some(path_spec) = c.get(ip.path_group).map(|m| m.as_str()) else {
                continue;
            };
            if path_spec.is_empty()
                || ip
                    .ignore_prefixes
                    .iter()
                    .any(|p| path_spec.starts_with(p.as_str()))
            {
                continue;
            }
            let alias = ip.alias_group.and_then(|g| c.get(g)).map(|m| m.as_str());
            let field = ip.field_group.and_then(|g| c.get(g)).map(|m| m.as_str());
            match (alias, field) {
                (Some(a), None) if container == Some(a) => {
                    if let Some(rel) =
                        resolve_import_specifier(reg, root_dir, from_rel, path_spec, all_files)
                    {
                        out.push(ModuleImportTarget {
                            target_rel: rel,
                            target_sym: Some(symbol.to_string()),
                        });
                    }
                }
                (Some(a), Some(f)) if container.is_none() && a == symbol => {
                    if let Some(rel) =
                        resolve_import_specifier(reg, root_dir, from_rel, path_spec, all_files)
                    {
                        out.push(ModuleImportTarget {
                            target_rel: rel,
                            target_sym: Some(f.to_string()),
                        });
                    }
                }
                (Some(a), None) if container.is_none() && a == symbol => {
                    if let Some(rel) =
                        resolve_import_specifier(reg, root_dir, from_rel, path_spec, all_files)
                    {
                        out.push(ModuleImportTarget {
                            target_rel: rel,
                            target_sym: None,
                        });
                    }
                }
                (None, _) => {
                    if let Some(rel) =
                        resolve_import_specifier(reg, root_dir, from_rel, path_spec, all_files)
                    {
                        out.push(ModuleImportTarget {
                            target_rel: rel,
                            target_sym: Some(symbol.to_string()),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    out
}
