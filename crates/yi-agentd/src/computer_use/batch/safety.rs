//! Safety gate for chat-mode batch desktop control:
//! - Self-protection over Yi Console daemon & local client PIDs/HWNDs/rects.
//! - Forbidden hotkey filter (blocks focus-stealing OS shortcuts).
//! - High-risk action classifier triggering explicit in-chat confirmation.

use super::capture::{BatchRect, ScreenSnapshot};
use super::hook;
use super::steps::BatchAction;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafetyDecision {
    Allow,
    RequireConfirm { risk_class: String, summary: String },
    Deny { key: &'static str, reason: String },
}

/// Self-protection and safety policy evaluated for every step inside `desktop_act`.
#[derive(Debug, Clone)]
pub struct SafetyGate {
    protected_pids: HashSet<u32>,
    protected_hwnds: HashSet<u64>,
    protected_rects: Vec<BatchRect>,
}

impl SafetyGate {
    pub fn new(extra_pids: &[u32], extra_hwnds: &[u64]) -> Self {
        let mut protected_pids = HashSet::new();
        protected_pids.insert(std::process::id());
        for &pid in extra_pids {
            if pid > 0 {
                protected_pids.insert(pid);
            }
        }
        let mut protected_hwnds = HashSet::new();
        for &hwnd in extra_hwnds {
            if hwnd > 0 {
                protected_hwnds.insert(hwnd);
            }
        }
        Self {
            protected_pids,
            protected_hwnds,
            protected_rects: Vec::new(),
        }
    }

    pub fn add_protected(&mut self, pids: &[u32], hwnds: &[u64], rects: &[BatchRect]) {
        for &pid in pids {
            if pid > 0 {
                self.protected_pids.insert(pid);
            }
        }
        for &hwnd in hwnds {
            if hwnd > 0 {
                self.protected_hwnds.insert(hwnd);
            }
        }
        self.protected_rects.extend(rects.iter().cloned());
    }

    #[cfg(test)]
    pub fn protected_pids(&self) -> &HashSet<u32> {
        &self.protected_pids
    }

    pub fn is_protected_target(&self, pid: Option<u32>, hwnd: Option<u64>) -> bool {
        pid.is_some_and(|p| self.protected_pids.contains(&p))
            || hwnd.is_some_and(|h| self.protected_hwnds.contains(&h))
    }

    pub fn point_in_protected_rects(&self, sx: f64, sy: f64) -> bool {
        self.protected_rects.iter().any(|r| {
            let rx = r.x as f64;
            let ry = r.y as f64;
            let rw = r.width as f64;
            let rh = r.height as f64;
            sx >= rx && sx <= rx + rw && sy >= ry && sy <= ry + rh
        })
    }

    pub fn point_hits_protected(&self, sx: f64, sy: f64) -> bool {
        if let Some((hwnd, pid)) = hook::window_at_point(sx.round() as i32, sy.round() as i32) {
            if self.is_protected_target(Some(pid), Some(hwnd)) {
                return true;
            }
        }
        self.point_in_protected_rects(sx, sy)
    }

    /// Evaluate whether `action` may execute in the current snapshot (before foreground switch).
    ///
    /// Background UIA/AX actions only validate element & target-window PID/HWND so an overlapping
    /// Yi Console window in Z-order never falsely blocks background delivery. Live foreground
    /// window and screen-point Z-order checks happen in `check_live_foreground_before_input`
    /// after foreground confirmation and `bring_to_front`.
    pub fn evaluate(&self, action: &BatchAction, snap: &ScreenSnapshot) -> SafetyDecision {
        if !action.is_write() {
            return SafetyDecision::Allow;
        }
        if let Some(deny) = self.check_forbidden_keys(action) {
            return deny;
        }
        if let Some(deny) = self.check_self_protection(action, snap) {
            return deny;
        }
        if let Some((risk_class, summary)) = classify_high_risk(action, snap) {
            return SafetyDecision::RequireConfirm { risk_class, summary };
        }
        SafetyDecision::Allow
    }

    /// Secondary live OS check run strictly right before foreground input (after foreground
    /// confirmation and `bring_to_front`), verifying neither the live foreground window nor the
    /// live Z-order window under target screen coordinates belongs to Yi Console.
    pub fn check_live_foreground_before_input(
        &self,
        action: &BatchAction,
        snap: &ScreenSnapshot,
    ) -> Option<SafetyDecision> {
        if !action.is_write()
            || matches!(action, BatchAction::FocusWindow { .. } | BatchAction::LaunchApp { .. })
        {
            return None;
        }
        let protected_err = || SafetyDecision::Deny {
            key: "computerUse.protectedTarget",
            reason: "Foreground target belongs to Yi Console and is protected from automation"
                .into(),
        };
        let desktop_coord = snap.capture_is_desktop
            && matches!(
                action,
                BatchAction::ClickPoint { .. }
                    | BatchAction::DoubleClickPoint { .. }
                    | BatchAction::RightClickPoint { .. }
                    | BatchAction::Drag { .. }
                    | BatchAction::Scroll {
                        alias: None,
                        x: Some(_),
                        y: Some(_),
                        ..
                    }
            );
        if !desktop_coord {
            if let Some((hwnd, pid)) = hook::foreground_window_info() {
                if self.is_protected_target(Some(pid), Some(hwnd)) {
                    return Some(protected_err());
                }
            }
        }
        match action {
            BatchAction::ClickElement { alias }
            | BatchAction::DoubleClickElement { alias }
            | BatchAction::RightClickElement { alias }
            | BatchAction::SetValue { alias, .. }
            | BatchAction::TypeText { alias: Some(alias), .. }
            | BatchAction::Scroll { alias: Some(alias), .. } => {
                if let Some(el) = snap.find_element(alias) {
                    if let Some(r) = &el.rect {
                        let cx = r.x as f64 + (r.width as f64) * 0.5;
                        let cy = r.y as f64 + (r.height as f64) * 0.5;
                        if self.point_hits_protected(cx, cy) {
                            return Some(protected_err());
                        }
                    }
                }
            }
            BatchAction::ClickPoint { x, y }
            | BatchAction::DoubleClickPoint { x, y }
            | BatchAction::RightClickPoint { x, y } => {
                let (sx, sy) = map_point(snap, *x, *y);
                if self.point_hits_protected(sx, sy) {
                    return Some(protected_err());
                }
            }
            BatchAction::Drag { x1, y1, x2, y2 } => {
                let (sx1, sy1) = map_point(snap, *x1, *y1);
                let (sx2, sy2) = map_point(snap, *x2, *y2);
                if self.point_hits_protected(sx1, sy1) || self.point_hits_protected(sx2, sy2) {
                    return Some(protected_err());
                }
            }
            BatchAction::Scroll { x: Some(x), y: Some(y), .. } => {
                let (sx, sy) = map_point(snap, *x, *y);
                if self.point_hits_protected(sx, sy) {
                    return Some(protected_err());
                }
            }
            _ => {}
        }
        None
    }

    fn check_forbidden_keys(&self, action: &BatchAction) -> Option<SafetyDecision> {
        let BatchAction::Hotkey { keys } = action else {
            return None;
        };
        let norm: Vec<String> = keys.iter().map(|k| normalize_key(k)).collect();
        let has = |name: &str| norm.iter().any(|k| k == name);
        let forbidden = (has("alt") && has("tab"))
            || (has("win") && has("tab"))
            || (has("ctrl") && has("alt") && has("delete"));
        if forbidden {
            return Some(SafetyDecision::Deny {
                key: "computerUse.forbiddenHotkey",
                reason: format!("Hotkey `{}` is blocked for safety", keys.join("+")),
            });
        }
        None
    }

    fn check_self_protection(
        &self,
        action: &BatchAction,
        snap: &ScreenSnapshot,
    ) -> Option<SafetyDecision> {
        let protected_err = || SafetyDecision::Deny {
            key: "computerUse.protectedTarget",
            reason: "Target belongs to Yi Console and is protected from automation".into(),
        };
        let active_is_protected = snap
            .active_window
            .as_ref()
            .is_some_and(|w| self.is_protected_target(Some(w.pid as u32), Some(w.window_id)));

        match action {
            BatchAction::ClickElement { alias }
            | BatchAction::DoubleClickElement { alias }
            | BatchAction::RightClickElement { alias }
            | BatchAction::SetValue { alias, .. }
            | BatchAction::TypeText { alias: Some(alias), .. }
            | BatchAction::Scroll { alias: Some(alias), .. } => {
                if active_is_protected {
                    return Some(protected_err());
                }
                if let Some(el) = snap.find_element(alias) {
                    if self.is_protected_target(Some(el.pid as u32), Some(el.window_id)) {
                        return Some(protected_err());
                    }
                }
            }
            BatchAction::ClickPoint { x, y }
            | BatchAction::DoubleClickPoint { x, y }
            | BatchAction::RightClickPoint { x, y } => {
                if active_is_protected {
                    return Some(protected_err());
                }
                let (sx, sy) = map_point(snap, *x, *y);
                if self.point_in_protected_rects(sx, sy) {
                    return Some(protected_err());
                }
            }
            BatchAction::Drag { x1, y1, x2, y2 } => {
                if active_is_protected {
                    return Some(protected_err());
                }
                let (sx1, sy1) = map_point(snap, *x1, *y1);
                let (sx2, sy2) = map_point(snap, *x2, *y2);
                if self.point_in_protected_rects(sx1, sy1)
                    || self.point_in_protected_rects(sx2, sy2)
                {
                    return Some(protected_err());
                }
            }
            BatchAction::Scroll { x: Some(x), y: Some(y), .. } => {
                if active_is_protected {
                    return Some(protected_err());
                }
                let (sx, sy) = map_point(snap, *x, *y);
                if self.point_in_protected_rects(sx, sy) {
                    return Some(protected_err());
                }
            }
            BatchAction::FocusWindow { query } => {
                if let Some(win) = snap.find_window_by_query(query) {
                    if self.is_protected_target(Some(win.pid as u32), Some(win.window_id)) {
                        return Some(protected_err());
                    }
                }
            }
            BatchAction::TypeText { alias: None, .. }
            | BatchAction::PressKey { .. }
            | BatchAction::Hotkey { .. }
            | BatchAction::Scroll { alias: None, .. }
            | BatchAction::InvokeMenu { .. } => {
                // Always verify the target window itself is not protected; live foreground checks
                // run right before foreground delivery so users chatting in Yi Console can still
                // trigger background menu invocations or foreground escalation prompts.
                if active_is_protected {
                    return Some(protected_err());
                }
            }
            _ => {}
        }
        None
    }
}

fn map_point(snap: &ScreenSnapshot, x: f64, y: f64) -> (f64, f64) {
    if let Some(ref f) = snap.frame {
        f.image_to_screen(x, y)
    } else {
        (x, y)
    }
}

fn normalize_key(k: &str) -> String {
    match k.trim().to_ascii_lowercase().as_str() {
        "control" | "lctrl" | "rctrl" => "ctrl".into(),
        "menu" | "option" | "lalt" | "ralt" => "alt".into(),
        "meta" | "super" | "cmd" | "command" | "lwin" | "rwin" => "win".into(),
        "del" => "delete".into(),
        other => other.to_string(),
    }
}

/// High-risk classifier for irreversible/destructive or credential-bearing desktop actions.
fn classify_high_risk(action: &BatchAction, snap: &ScreenSnapshot) -> Option<(String, String)> {
    const DESTRUCTIVE_WORDS: &[&str] = &[
        "delete",
        "remove",
        "erase",
        "format",
        "uninstall",
        "pay",
        "purchase",
        "checkout",
        "transfer",
        "shutdown",
        "restart",
    ];
    match action {
        BatchAction::ClickElement { alias }
        | BatchAction::DoubleClickElement { alias }
        | BatchAction::RightClickElement { alias } => {
            let el = snap.find_element(alias)?;
            let name_l = el.name.to_ascii_lowercase();
            if DESTRUCTIVE_WORDS.iter().any(|w| has_word(&name_l, w)) {
                return Some((
                    "destructive_click".into(),
                    format!("Click \"{}\" ({})", el.name, el.role),
                ));
            }
            None
        }
        BatchAction::SetValue { alias, value } => {
            if let Some(res) = check_sensitive_field(snap, alias) {
                return Some(res);
            }
            check_destructive_command(value)
        }
        BatchAction::TypeText { text, alias } => {
            if let Some(a) = alias {
                if let Some(res) = check_sensitive_field(snap, a) {
                    return Some(res);
                }
            }
            check_destructive_command(text)
        }
        BatchAction::Hotkey { keys } => {
            let norm: Vec<String> = keys.iter().map(|k| normalize_key(k)).collect();
            let has = |k: &str| norm.iter().any(|x| x == k);
            if (has("alt") && has("f4")) || (has("shift") && has("delete")) {
                return Some((
                    "destructive_hotkey".into(),
                    format!("Send hotkey {}", keys.join("+")),
                ));
            }
            None
        }
        _ => None,
    }
}

fn check_sensitive_field(snap: &ScreenSnapshot, alias: &str) -> Option<(String, String)> {
    let el = snap.find_element(alias)?;
    let name_l = el.name.to_ascii_lowercase();
    let role_l = el.role.to_ascii_lowercase();
    if role_l.contains("password") || name_l.contains("password") || name_l.contains("secret") {
        Some((
            "credential_input".into(),
            format!("Enter text into sensitive field \"{}\"", el.name),
        ))
    } else {
        None
    }
}

fn check_destructive_command(text: &str) -> Option<(String, String)> {
    let l = text.to_ascii_lowercase();
    if l.contains("rm -rf") || l.contains("format c:") || l.contains("del /f") {
        Some((
            "destructive_command".into(),
            "Type potentially destructive shell command".into(),
        ))
    } else {
        None
    }
}

fn has_word(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == needle)
}
