//! Batch step parser & validator for `desktop_act`.
//!
//! Accepts both compact DSL lines (e.g. `set #e1 "Alice Chen"`, `click #e4`, `look window`)
//! and structured JSON step objects (e.g. `{"action":"set","target":"#e1","value":"Alice Chen"}`).

use anyhow::{bail, Result};
use serde_json::Value;

/// Maximum number of steps allowed in a single `desktop_act` batch.
pub const MAX_BATCH_STEPS: usize = 24;

/// Target scope for a `look` barrier step.
#[derive(Debug, Clone, PartialEq)]
pub enum LookTarget {
    /// Capture target window UIA + compact screenshot (or full desktop if no window).
    Auto,
    /// Capture full desktop screenshot.
    Screen,
    /// Capture target window screenshot + UIA.
    Window,
    /// Capture zoomed view around a UIA element alias (e.g. `#e5`).
    Element(String),
    /// Capture zoomed view around a region `(x, y, w, h)` in image coordinates.
    Region { x: f64, y: f64, w: f64, h: f64 },
}

/// Parsed single step inside a `desktop_act` batch.
#[derive(Debug, Clone, PartialEq)]
pub enum BatchAction {
    ClickElement { alias: String },
    ClickPoint { x: f64, y: f64 },
    DoubleClickElement { alias: String },
    DoubleClickPoint { x: f64, y: f64 },
    RightClickElement { alias: String },
    RightClickPoint { x: f64, y: f64 },
    SetValue { alias: String, value: String },
    TypeText { text: String, alias: Option<String> },
    PressKey { key: String },
    Hotkey { keys: Vec<String> },
    Scroll { dx: i32, dy: i32, alias: Option<String>, x: Option<f64>, y: Option<f64> },
    Drag { x1: f64, y1: f64, x2: f64, y2: f64 },
    InvokeMenu { path: Vec<String> },
    FocusWindow { query: String },
    LaunchApp { name: String },
    Wait { ms: u64 },
    Look { target: LookTarget },
    AskUser { message: String },
}

impl BatchAction {
    /// True if this step terminates the current batch so the model receives fresh state or pauses.
    pub fn is_barrier(&self) -> bool {
        matches!(self, Self::Look { .. } | Self::AskUser { .. })
    }

    /// True if this step mutates OS desktop state when executed.
    pub fn is_write(&self) -> bool {
        !matches!(self, Self::Wait { .. } | Self::Look { .. } | Self::AskUser { .. })
    }

    /// True if this step targets an accessibility element (`#eN` / `element_token`) or menu path
    /// and can be attempted via background UIA/AX delivery without stealing OS foreground focus.
    pub fn supports_background_delivery(&self) -> bool {
        matches!(
            self,
            Self::ClickElement { .. }
                | Self::DoubleClickElement { .. }
                | Self::RightClickElement { .. }
                | Self::SetValue { .. }
                | Self::InvokeMenu { .. }
                | Self::TypeText { alias: Some(_), .. }
                | Self::Scroll { alias: Some(_), .. }
        )
    }

    /// Short human-readable label for timeline events, safety prompts, and batch reports.
    pub fn summary(&self) -> String {
        match self {
            Self::ClickElement { alias } => format!("click {alias}"),
            Self::ClickPoint { x, y } => format!("click {:.0} {:.0}", x, y),
            Self::DoubleClickElement { alias } => format!("dblclick {alias}"),
            Self::DoubleClickPoint { x, y } => format!("dblclick {:.0} {:.0}", x, y),
            Self::RightClickElement { alias } => format!("rightclick {alias}"),
            Self::RightClickPoint { x, y } => format!("rightclick {:.0} {:.0}", x, y),
            Self::SetValue { alias, value } => format!("set {alias} {:?}", truncate_preview(value, 48)),
            Self::TypeText { text, alias: Some(a) } => {
                format!("type {a} {:?}", truncate_preview(text, 48))
            }
            Self::TypeText { text, alias: None } => {
                format!("type {:?}", truncate_preview(text, 48))
            }
            Self::PressKey { key } => format!("key {key}"),
            Self::Hotkey { keys } => format!("hotkey {}", keys.join("+")),
            Self::Scroll { dx, dy, alias: Some(a), .. } => format!("scroll {a} dx={dx} dy={dy}"),
            Self::Scroll { dx, dy, alias: None, .. } => format!("scroll dx={dx} dy={dy}"),
            Self::Drag { x1, y1, x2, y2 } => {
                format!("drag {:.0} {:.0} -> {:.0} {:.0}", x1, y1, x2, y2)
            }
            Self::InvokeMenu { path } => format!("menu {}", path.join(" > ")),
            Self::FocusWindow { query } => format!("focus {:?}", truncate_preview(query, 48)),
            Self::LaunchApp { name } => format!("launch {:?}", truncate_preview(name, 48)),
            Self::Wait { ms } => format!("wait {ms}"),
            Self::Look { target } => match target {
                LookTarget::Auto => "look".into(),
                LookTarget::Screen => "look screen".into(),
                LookTarget::Window => "look window".into(),
                LookTarget::Element(a) => format!("look {a}"),
                LookTarget::Region { x, y, w, h } => {
                    format!("look {:.0} {:.0} {:.0} {:.0}", x, y, w, h)
                }
            },
            Self::AskUser { message } => format!("ask {:?}", truncate_preview(message, 64)),
        }
    }
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

/// Strip optional markdown list prefixes (`- `, `* `, `1. `) and backticks.
fn clean_line(raw: &str) -> &str {
    let mut s = raw.trim();
    if s.starts_with("```") || s.starts_with("//") {
        return "";
    }
    if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
        s = rest.trim_start();
    } else {
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > 0
            && i + 1 < bytes.len()
            && (bytes[i] == b'.' || bytes[i] == b')')
            && bytes[i + 1] == b' '
        {
            s = s[i + 2..].trim_start();
        }
    }
    s.trim_matches('`').trim()
}

/// Tokenize one compact step line supporting single/double quotes and backslash escapes.
fn tokenize(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' || c == '\'' {
            let quote = c;
            chars.next();
            let mut buf = String::new();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    match chars.next() {
                        Some('n') => buf.push('\n'),
                        Some('t') => buf.push('\t'),
                        Some('r') => buf.push('\r'),
                        Some(other) => buf.push(other),
                        None => break,
                    }
                } else if ch == quote {
                    break;
                } else {
                    buf.push(ch);
                }
            }
            out.push(buf);
        } else {
            let mut buf = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() {
                    break;
                }
                buf.push(ch);
                chars.next();
            }
            out.push(buf);
        }
    }
    out
}

/// Normalize `#e3` / `e3` into `#e3`, or accept a raw `element_token` when non-numeric.
pub fn parse_element_alias(tok: &str) -> Option<String> {
    let trimmed = tok.trim().trim_end_matches(',');
    let rest = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let digits = rest.strip_prefix('e').or_else(|| rest.strip_prefix('E'))?;
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("#e{digits}"))
    } else {
        None
    }
}

fn parse_target_ref(tok: &str) -> Option<String> {
    let t = tok.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(a) = parse_element_alias(t) {
        return Some(a);
    }
    // Accept opaque `element_token` strings when explicitly provided in JSON objects.
    Some(t.to_string())
}

fn parse_f64(tok: &str) -> Option<f64> {
    tok.trim()
        .trim_end_matches(',')
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

fn is_single_wrapped_quote(rest: &str, quote: char) -> bool {
    let mut chars = rest.chars();
    if chars.next() != Some(quote) {
        return false;
    }
    let mut escaped = false;
    let mut saw_closing = false;
    while let Some(ch) = chars.next() {
        if saw_closing {
            // Extra tokens follow the first closing quote (e.g. `"Yes" or "No"`): keep verbatim.
            return false;
        }
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            saw_closing = true;
        }
    }
    saw_closing
}

fn rest_after_verb(line: &str, verb_len: usize) -> String {
    let rest = line[verb_len..].trim();
    if (rest.starts_with('"') && is_single_wrapped_quote(rest, '"'))
        || (rest.starts_with('\'') && is_single_wrapped_quote(rest, '\''))
    {
        tokenize(rest).into_iter().next().unwrap_or_default()
    } else {
        rest.to_string()
    }
}

/// Parse one compact string step into a `BatchAction`.
pub fn parse_step_line(raw: &str) -> Option<BatchAction> {
    let line = clean_line(raw);
    if line.is_empty() {
        return None;
    }
    let tokens = tokenize(line);
    let verb = tokens.first()?.to_ascii_lowercase();
    match verb.as_str() {
        "click" => {
            if tokens.len() >= 2 {
                if let Some(alias) = parse_element_alias(&tokens[1]) {
                    return Some(BatchAction::ClickElement { alias });
                }
            }
            if tokens.len() >= 3 {
                if let (Some(x), Some(y)) = (parse_f64(&tokens[1]), parse_f64(&tokens[2])) {
                    return Some(BatchAction::ClickPoint { x, y });
                }
            }
            None
        }
        "dblclick" | "double_click" | "doubleclick" => {
            if tokens.len() >= 2 {
                if let Some(alias) = parse_element_alias(&tokens[1]) {
                    return Some(BatchAction::DoubleClickElement { alias });
                }
            }
            if tokens.len() >= 3 {
                if let (Some(x), Some(y)) = (parse_f64(&tokens[1]), parse_f64(&tokens[2])) {
                    return Some(BatchAction::DoubleClickPoint { x, y });
                }
            }
            None
        }
        "rightclick" | "right_click" => {
            if tokens.len() >= 2 {
                if let Some(alias) = parse_element_alias(&tokens[1]) {
                    return Some(BatchAction::RightClickElement { alias });
                }
            }
            if tokens.len() >= 3 {
                if let (Some(x), Some(y)) = (parse_f64(&tokens[1]), parse_f64(&tokens[2])) {
                    return Some(BatchAction::RightClickPoint { x, y });
                }
            }
            None
        }
        "set" | "set_value" => {
            if tokens.len() >= 3 {
                let alias = parse_element_alias(&tokens[1])?;
                let value = if tokens.len() == 3 {
                    tokens[2].clone()
                } else {
                    tokens[2..].join(" ")
                };
                return Some(BatchAction::SetValue { alias, value });
            }
            None
        }
        "type" | "type_text" => {
            if tokens.len() >= 3 {
                // Support both `type #e1 "text"` (leading alias) and `type "text" #e1` (trailing alias).
                if let Some(alias) = parse_element_alias(&tokens[1]) {
                    let text = if tokens.len() == 3 {
                        tokens[2].clone()
                    } else {
                        tokens[2..].join(" ")
                    };
                    return Some(BatchAction::TypeText { text, alias: Some(alias) });
                }
                if let Some(alias) = tokens.last().and_then(|t| parse_element_alias(t)) {
                    let body = &tokens[1..tokens.len() - 1];
                    if !body.is_empty() {
                        let text = if body.len() == 1 {
                            body[0].clone()
                        } else {
                            body.join(" ")
                        };
                        return Some(BatchAction::TypeText { text, alias: Some(alias) });
                    }
                }
            }
            if tokens.len() == 2 {
                Some(BatchAction::TypeText { text: tokens[1].clone(), alias: None })
            } else if tokens.len() > 2 {
                Some(BatchAction::TypeText {
                    text: rest_after_verb(line, tokens[0].len()),
                    alias: None,
                })
            } else {
                None
            }
        }
        "key" | "press" | "press_key" => {
            let key = tokens.get(1)?.trim();
            if key.is_empty() {
                None
            } else {
                Some(BatchAction::PressKey { key: key.to_string() })
            }
        }
        "hotkey" | "shortcut" => {
            let raw_keys = tokens.get(1..)?;
            if raw_keys.is_empty() {
                return None;
            }
            let mut keys = Vec::new();
            for part in raw_keys {
                for k in part.split('+') {
                    let k = k.trim();
                    if !k.is_empty() {
                        keys.push(k.to_string());
                    }
                }
            }
            if keys.is_empty() { None } else { Some(BatchAction::Hotkey { keys }) }
        }
        "scroll" => {
            if tokens.len() < 2 {
                return None;
            }
            // Accept alias either leading (`scroll #e3 -5` / `scroll #e3 down 5`) or trailing (`scroll -5 #e3` / `scroll down 5 #e3`).
            let mut args = &tokens[1..];
            let mut alias = None;
            if let Some(a) = args.first().and_then(|t| parse_element_alias(t)) {
                alias = Some(a);
                args = &args[1..];
            } else if args.len() >= 2 {
                if let Some(a) = args.last().and_then(|t| parse_element_alias(t)) {
                    alias = Some(a);
                    args = &args[..args.len() - 1];
                }
            }
            if args.is_empty() {
                return None;
            }
            let arg1 = args[0].to_ascii_lowercase();
            let amount = args
                .get(1)
                .and_then(|t| t.parse::<i32>().ok())
                .unwrap_or(3)
                .clamp(1, 30);
            match arg1.as_str() {
                "down" => Some(BatchAction::Scroll { dx: 0, dy: -amount, alias, x: None, y: None }),
                "up" => Some(BatchAction::Scroll { dx: 0, dy: amount, alias, x: None, y: None }),
                "left" => Some(BatchAction::Scroll { dx: -amount, dy: 0, alias, x: None, y: None }),
                "right" => Some(BatchAction::Scroll { dx: amount, dy: 0, alias, x: None, y: None }),
                _ => {
                    let first = args[0].parse::<i32>().ok()?.clamp(-30, 30);
                    if args.len() == 1 {
                        // Single numeric argument: `scroll dy [#eN]` (e.g. `scroll -5 #e3`).
                        Some(BatchAction::Scroll { dx: 0, dy: first, alias, x: None, y: None })
                    } else {
                        let dy = args[1].parse::<i32>().ok()?.clamp(-30, 30);
                        let x = args.get(2).and_then(|t| parse_f64(t));
                        let y = args.get(3).and_then(|t| parse_f64(t));
                        Some(BatchAction::Scroll { dx: first, dy, alias, x, y })
                    }
                }
            }
        }
        "drag" => {
            if tokens.len() >= 5 {
                let x1 = parse_f64(&tokens[1])?;
                let y1 = parse_f64(&tokens[2])?;
                let x2 = parse_f64(&tokens[3])?;
                let y2 = parse_f64(&tokens[4])?;
                Some(BatchAction::Drag { x1, y1, x2, y2 })
            } else {
                None
            }
        }
        "menu" | "invoke_menu" => {
            let path: Vec<String> = tokens
                .get(1..)?
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s != ">")
                .collect();
            if path.is_empty() { None } else { Some(BatchAction::InvokeMenu { path }) }
        }
        "focus" | "activate" | "bring_to_front" => {
            let query = if tokens.len() == 2 {
                tokens[1].clone()
            } else if tokens.len() > 2 {
                rest_after_verb(line, tokens[0].len())
            } else {
                return None;
            };
            if query.trim().is_empty() { None } else { Some(BatchAction::FocusWindow { query }) }
        }
        "launch" | "open" | "launch_app" => {
            let name = if tokens.len() == 2 {
                tokens[1].clone()
            } else if tokens.len() > 2 {
                rest_after_verb(line, tokens[0].len())
            } else {
                return None;
            };
            if name.trim().is_empty() { None } else { Some(BatchAction::LaunchApp { name }) }
        }
        "wait" | "sleep" => {
            let ms = tokens.get(1)?.parse::<u64>().ok()?.clamp(50, 3_000);
            Some(BatchAction::Wait { ms })
        }
        "look" | "observe" | "screenshot" => {
            let target = match tokens.get(1).map(|s| s.to_ascii_lowercase()).as_deref() {
                None | Some("auto") => LookTarget::Auto,
                Some("screen" | "desktop" | "full") => LookTarget::Screen,
                Some("window" | "win") => LookTarget::Window,
                Some(_) if tokens.len() == 2 => {
                    if let Some(alias) = parse_element_alias(&tokens[1]) {
                        LookTarget::Element(alias)
                    } else {
                        LookTarget::Auto
                    }
                }
                Some(_) if tokens.len() >= 5 => {
                    if let (Some(x), Some(y), Some(w), Some(h)) = (
                        parse_f64(&tokens[1]),
                        parse_f64(&tokens[2]),
                        parse_f64(&tokens[3]),
                        parse_f64(&tokens[4]),
                    ) {
                        LookTarget::Region { x, y, w, h }
                    } else {
                        LookTarget::Auto
                    }
                }
                _ => LookTarget::Auto,
            };
            Some(BatchAction::Look { target })
        }
        "ask" | "confirm" => {
            let message = if tokens.len() == 2 {
                tokens[1].clone()
            } else if tokens.len() > 2 {
                rest_after_verb(line, tokens[0].len())
            } else {
                "Please confirm before continuing".into()
            };
            Some(BatchAction::AskUser { message })
        }
        _ => None,
    }
}

/// Parse one structured JSON step object (or string) into a `BatchAction`.
pub fn parse_step_value(v: &Value) -> Result<BatchAction> {
    if let Some(s) = v.as_str() {
        return parse_step_line(s)
            .ok_or_else(|| anyhow::anyhow!("Invalid desktop step syntax: `{s}`"));
    }
    let Some(obj) = v.as_object() else {
        bail!("Each step must be a compact string (e.g. `click #e3`) or a JSON object");
    };
    let action = obj
        .get("action")
        .or_else(|| obj.get("op"))
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| anyhow::anyhow!("Step object is missing `action`"))?;

    let target_ref = obj
        .get("target")
        .or_else(|| obj.get("element"))
        .or_else(|| obj.get("element_token"))
        .or_else(|| obj.get("alias"))
        .and_then(Value::as_str)
        .and_then(parse_target_ref);
    let x = obj.get("x").and_then(Value::as_f64).filter(|n| n.is_finite());
    let y = obj.get("y").and_then(Value::as_f64).filter(|n| n.is_finite());

    match action.as_str() {
        "click" => {
            if let Some(alias) = target_ref {
                Ok(BatchAction::ClickElement { alias })
            } else if let (Some(x), Some(y)) = (x, y) {
                Ok(BatchAction::ClickPoint { x, y })
            } else {
                bail!("`click` requires `target` (e.g. `#e3`) or `(x, y)`")
            }
        }
        "dblclick" | "double_click" | "doubleclick" => {
            if let Some(alias) = target_ref {
                Ok(BatchAction::DoubleClickElement { alias })
            } else if let (Some(x), Some(y)) = (x, y) {
                Ok(BatchAction::DoubleClickPoint { x, y })
            } else {
                bail!("`double_click` requires `target` or `(x, y)`")
            }
        }
        "rightclick" | "right_click" => {
            if let Some(alias) = target_ref {
                Ok(BatchAction::RightClickElement { alias })
            } else if let (Some(x), Some(y)) = (x, y) {
                Ok(BatchAction::RightClickPoint { x, y })
            } else {
                bail!("`right_click` requires `target` or `(x, y)`")
            }
        }
        "set" | "set_value" => {
            let alias = target_ref.ok_or_else(|| anyhow::anyhow!("`set` requires `target` (e.g. `#e1`)"))?;
            let value = obj
                .get("value")
                .or_else(|| obj.get("text"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("`set` requires string `value`"))?
                .to_string();
            Ok(BatchAction::SetValue { alias, value })
        }
        "type" | "type_text" => {
            let text = obj
                .get("text")
                .or_else(|| obj.get("value"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("`type` requires string `text`"))?
                .to_string();
            Ok(BatchAction::TypeText { text, alias: target_ref })
        }
        "key" | "press" | "press_key" => {
            let key = obj
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("`press_key` requires non-empty `key`"))?
                .to_string();
            Ok(BatchAction::PressKey { key })
        }
        "hotkey" | "shortcut" => {
            let mut keys = Vec::new();
            if let Some(arr) = obj.get("keys").and_then(Value::as_array) {
                for item in arr {
                    if let Some(k) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        keys.push(k.to_string());
                    }
                }
            } else if let Some(s) = obj.get("keys").or_else(|| obj.get("key")).and_then(Value::as_str) {
                for k in s.split('+') {
                    let k = k.trim();
                    if !k.is_empty() {
                        keys.push(k.to_string());
                    }
                }
            }
            if keys.is_empty() {
                bail!("`hotkey` requires `keys` array or plus-separated string");
            }
            Ok(BatchAction::Hotkey { keys })
        }
        "scroll" => {
            if let Some(dir) = obj.get("direction").and_then(Value::as_str) {
                let amt = obj.get("amount").and_then(Value::as_i64).unwrap_or(3).clamp(1, 30) as i32;
                let (dx, dy) = match dir.trim().to_ascii_lowercase().as_str() {
                    "down" => (0, -amt),
                    "up" => (0, amt),
                    "left" => (-amt, 0),
                    "right" => (amt, 0),
                    other => bail!("Unknown scroll direction `{other}`"),
                };
                return Ok(BatchAction::Scroll { dx, dy, alias: target_ref, x, y });
            }
            let dx = obj.get("dx").or_else(|| obj.get("delta_x")).and_then(Value::as_i64).unwrap_or(0).clamp(-30, 30) as i32;
            let dy = obj.get("dy").or_else(|| obj.get("delta_y")).and_then(Value::as_i64).unwrap_or(-3).clamp(-30, 30) as i32;
            Ok(BatchAction::Scroll { dx, dy, alias: target_ref, x, y })
        }
        "drag" => {
            let x1 = obj.get("from_x").or_else(|| obj.get("x1")).and_then(Value::as_f64).ok_or_else(|| anyhow::anyhow!("`drag` requires `from_x`"))?;
            let y1 = obj.get("from_y").or_else(|| obj.get("y1")).and_then(Value::as_f64).ok_or_else(|| anyhow::anyhow!("`drag` requires `from_y`"))?;
            let x2 = obj.get("to_x").or_else(|| obj.get("x2")).and_then(Value::as_f64).ok_or_else(|| anyhow::anyhow!("`drag` requires `to_x`"))?;
            let y2 = obj.get("to_y").or_else(|| obj.get("y2")).and_then(Value::as_f64).ok_or_else(|| anyhow::anyhow!("`drag` requires `to_y`"))?;
            Ok(BatchAction::Drag { x1, y1, x2, y2 })
        }
        "menu" | "invoke_menu" => {
            let path: Vec<String> = obj
                .get("path")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if path.is_empty() {
                bail!("`invoke_menu` requires non-empty `path` array");
            }
            Ok(BatchAction::InvokeMenu { path })
        }
        "focus" | "activate" | "bring_to_front" => {
            let query = obj
                .get("title")
                .or_else(|| obj.get("query"))
                .or_else(|| obj.get("window"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("`focus` requires `title` or `query`"))?
                .to_string();
            Ok(BatchAction::FocusWindow { query })
        }
        "launch" | "open" | "launch_app" => {
            let name = obj
                .get("name")
                .or_else(|| obj.get("app"))
                .or_else(|| obj.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("`launch` requires `name`"))?
                .to_string();
            Ok(BatchAction::LaunchApp { name })
        }
        "wait" | "sleep" => {
            let ms = obj.get("ms").or_else(|| obj.get("duration_ms")).and_then(Value::as_u64).unwrap_or(250).clamp(50, 3_000);
            Ok(BatchAction::Wait { ms })
        }
        "look" | "observe" | "screenshot" => {
            let scope = obj.get("scope").or_else(|| obj.get("target")).and_then(Value::as_str).unwrap_or("auto");
            let target = match scope.trim().to_ascii_lowercase().as_str() {
                "" | "auto" => LookTarget::Auto,
                "screen" | "desktop" | "full" => LookTarget::Screen,
                "window" | "win" => LookTarget::Window,
                _ => {
                    if let Some(a) = parse_element_alias(scope) {
                        LookTarget::Element(a)
                    } else {
                        LookTarget::Auto
                    }
                }
            };
            Ok(BatchAction::Look { target })
        }
        "ask" | "confirm" => {
            let message = obj
                .get("message")
                .or_else(|| obj.get("question"))
                .and_then(Value::as_str)
                .unwrap_or("Please confirm before continuing")
                .to_string();
            Ok(BatchAction::AskUser { message })
        }
        other => bail!("Unsupported desktop step action `{other}`"),
    }
}

/// Parse `steps` input from `desktop_act` (either an array of strings/objects or a multiline string).
pub fn parse_steps(v: &Value) -> Result<Vec<BatchAction>> {
    let mut actions = Vec::new();
    if let Some(s) = v.as_str() {
        for line in s.lines() {
            if let Some(act) = parse_step_line(line) {
                actions.push(act);
                if actions.len() >= MAX_BATCH_STEPS {
                    break;
                }
            }
        }
    } else if let Some(arr) = v.as_array() {
        if arr.len() > MAX_BATCH_STEPS {
            bail!("Too many steps in one batch (max {MAX_BATCH_STEPS})");
        }
        for item in arr {
            actions.push(parse_step_value(item)?);
        }
    } else {
        bail!("`steps` must be an array of step strings/objects or a newline-separated string");
    }
    if actions.is_empty() {
        bail!("`steps` must contain at least one valid desktop action");
    }
    Ok(actions)
}
