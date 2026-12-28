use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// No chrono dependency; a hand-written UTC formatter just for logs and date grouping
pub fn now_rfc3339() -> String {
    let ms = now_ms();
    let (y, mo, d, h, mi, s) = civil(ms / 1000);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{:03}Z", ms % 1000)
}

/// Millisecond timestamp -> "YYYY-MM-DD" (with the given timezone offset in minutes)
pub fn day_of(ms: i64, tz_offset_min: i64) -> String {
    let (y, mo, d, ..) = civil(ms.div_euclid(1000) + tz_offset_min * 60);
    format!("{y:04}-{mo:02}-{d:02}")
}

/// Start-of-day UTC millisecond timestamp for a "YYYY-MM-DD" calendar date in the given timezone offset
pub fn day_start_ms(day: &str, tz_offset_min: i64) -> Option<i64> {
    let b = day.as_bytes();
    if b.len() != 10 || !day.is_ascii() || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = day[0..4].parse().ok()?;
    let mo: i64 = day[5..7].parse().ok()?;
    let d: i64 = day[8..10].parse().ok()?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let m = if mo <= 2 { mo + 9 } else { mo - 3 };
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * m + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let (cy, cmo, cd, ..) = civil(days * 86400);
    if cy != y || cmo as i64 != mo || cd as i64 != d {
        return None;
    }
    Some((days * 86400 - tz_offset_min * 60) * 1000)
}

fn civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // Howard Hinnant's civil_from_days
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
    )
}

/// Parse an RFC3339 / ISO8601 time (only UTC `Z` and `+hh:mm` offsets); None on failure
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut i = 19;
    let mut ms = 0i64;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = &s[start..i];
        let frac3: String = frac.chars().chain("000".chars()).take(3).collect();
        ms = frac3.parse().unwrap_or(0);
    }
    let mut offset = 0i64;
    if let Some(&c) = b.get(i) {
        if c == b'+' || c == b'-' {
            let oh = num(i + 1..i + 3)?;
            let om = num(i + 4..i + 6).unwrap_or(0);
            offset = (oh * 60 + om) * if c == b'+' { 1 } else { -1 };
        }
    }
    let m = if mo <= 2 { mo + 9 } else { mo - 3 };
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * m + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 86400 + h * 3600 + mi * 60 + sec) - offset * 60) * 1000 + ms)
}

/// Files containing secrets are readable and writable only by the owner
pub fn restrict_file(p: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = p;
}

/// Shared internal `<yi-*>` system wrapper tags prepended to prompts before delivery.
/// Keeping this single list in `util` ensures `store.rs` search cleaning, `deliver.rs` prefix
/// stripping, and `codex` skill-rewrite scanning stay 100% in sync across all future commands.
pub const SYSTEM_WRAPPER_TAGS: &[&str] = &[
    "yi-account-handoff",
    "yi-workspace-handoff",
    "yi-side-context",
    "yi-rewind-context",
    "yi-session-naming",
    "yi-collab-notify",
    "yi-schedule",
    "yi-cmd",
];

/// Shared Bot owner sync wrapper tags prepended to `bot-owner` messages.
pub const OWNER_SYNC_TAGS: &[&str] = &[
    "notes",
    "soul-updated",
    "memories",
    "connectors",
    "connectors-updated",
    "sops",
    "sops-updated",
];

/// If `trimmed` starts with `<tag>` or `<tag ...>` for any tag in `allowed_tags` (ignoring `>`
/// inside double-quoted attribute values) and has a matching `</tag>`, return the byte offset
/// immediately after `</tag>`.
pub fn match_leading_tagged_block_end(trimmed: &str, allowed_tags: &[&str]) -> Option<usize> {
    let after_lt = trimmed.strip_prefix('<')?;
    let mut matched = None;
    for &tag in allowed_tags {
        if let Some(rest) = after_lt.strip_prefix(tag) {
            if rest.starts_with('>') || rest.starts_with(char::is_whitespace) {
                matched = Some((tag, rest));
                break;
            }
        }
    }
    let (tag, rest) = matched?;
    let mut in_quote = false;
    let mut open_end = None;
    for (idx, b) in rest.bytes().enumerate() {
        if b == b'"' {
            in_quote = !in_quote;
        } else if b == b'>' && !in_quote {
            open_end = Some(idx);
            break;
        }
    }
    let gt_idx = open_end?;
    let after_open_offset = 1 + tag.len() + gt_idx + 1;
    let after_open = &trimmed[after_open_offset..];
    let close_tag = format!("</{tag}>");
    let close_idx = after_open.find(&close_tag)?;
    Some(after_open_offset + close_idx + close_tag.len())
}

/// Strip all leading `<tag ...>...</tag>` blocks whose tag name is in `allowed_tags`.
pub fn strip_leading_tagged_blocks<'a>(mut s: &'a str, allowed_tags: &[&str]) -> &'a str {
    loop {
        let trimmed = s.trim_start();
        let Some(end) = match_leading_tagged_block_end(trimmed, allowed_tags) else {
            return trimmed;
        };
        s = &trimmed[end..];
    }
}

/// Truncate overly long strings (on character boundaries)
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// `/bin/bash -lc 'touch x'` -> `touch x`
pub(crate) fn strip_shell_wrapper(cmd: &str) -> String {
    for prefix in ["/bin/bash -lc ", "bash -lc ", "/bin/zsh -lc ", "/bin/sh -c "] {
        if let Some(rest) = cmd.strip_prefix(prefix) {
            let r = rest.trim();
            if r.len() >= 2 && r.starts_with('\'') && r.ends_with('\'') {
                return r[1..r.len() - 1].to_string();
            }
            return r.to_string();
        }
    }
    cmd.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_roundtrip() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso("2026-10-27T12:38:04.012Z"), Some(1793104684012));
        assert_eq!(
            parse_iso("2026-10-27T20:38:04.012+08:00"),
            Some(1793104684012)
        );
        assert_eq!(day_of(1793104684012, 0), "2026-10-27");
        assert_eq!(day_of(1793104684012, 12 * 60), "2026-10-28");
    }

    #[test]
    fn day_start_roundtrip() {
        for tz in [-420, 0, 480] {
            for day in ["2024-02-29", "2026-01-01", "2026-11-27", "2026-12-31"] {
                let start = day_start_ms(day, tz).unwrap();
                assert_eq!(day_of(start, tz), day);
                assert_eq!(day_of(start + 86_399_999, tz), day);
                assert_ne!(day_of(start - 1, tz), day);
                assert_ne!(day_of(start + 86_400_000, tz), day);
            }
        }
        assert_eq!(day_start_ms("2026-02-29", 0), None);
        assert_eq!(day_start_ms("2026-02-31", 480), None);
        assert_eq!(day_start_ms("2026-04-31", 0), None);
        assert_eq!(day_start_ms("2026-13-01", 0), None);
        assert_eq!(day_start_ms("2026/11/27", 0), None);
        assert_eq!(day_start_ms("bad", 0), None);
    }

    #[test]
    fn truncate_cjk() {
        assert_eq!(truncate("你好世界", 7), "你好…");
    }
}
