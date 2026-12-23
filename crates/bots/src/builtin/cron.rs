//! Five-field cron expressions (minute hour day-of-month month day-of-week) in local time.
//! Supports `*`, lists, ranges and steps; day of week 0-7 (0 and 7 are Sunday).

use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDateTime, Offset, TimeZone, Timelike};
use yi_proto::{error_codes, AppError};

#[derive(Debug, Clone, PartialEq)]
pub struct Cron {
    minute: Vec<bool>,
    hour: Vec<bool>,
    dom: Vec<bool>,
    month: Vec<bool>,
    dow: Vec<bool>,
    dom_any: bool,
    dow_any: bool,
}

fn field(s: &str, min: u32, max: u32) -> Result<(Vec<bool>, bool)> {
    let mut set = vec![false; max as usize + 1];
    let any = s == "*";
    for part in s.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, st)) => (
                r,
                st.parse::<u32>().map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.cronInvalidStep",
                        format!("Invalid cron step: {part}"),
                    )
                    .param("part", part)
                })?,
            ),
            None => (part, 1),
        };
        if step == 0 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.cronInvalidStep",
                format!("Invalid cron step: {part}"),
            )
            .param("part", part)
            .into());
        }
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse::<u32>().map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.cronInvalidRange",
                        format!("Invalid cron range: {part}"),
                    )
                    .param("part", part)
                })?,
                b.parse::<u32>().map_err(|_| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "connector.cronInvalidRange",
                        format!("Invalid cron range: {part}"),
                    )
                    .param("part", part)
                })?,
            )
        } else {
            let v: u32 = range.parse().map_err(|_| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "connector.cronInvalidValue",
                    format!("Invalid cron value: {part}"),
                )
                .param("part", part)
            })?;
            (v, if part.contains('/') { max } else { v })
        };
        if lo < min || hi > max || lo > hi {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.cronOutOfRange",
                format!("Cron value out of range: {part}"),
            )
            .param("part", part)
            .into());
        }
        let mut v = lo;
        while v <= hi {
            set[v as usize] = true;
            let Some(next_v) = v.checked_add(step) else {
                break;
            };
            v = next_v;
        }
    }
    Ok((set, any))
}

fn max_days_in_month(month: usize) -> usize {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    }
}

impl Cron {
    pub fn parse(expr: &str) -> Result<Cron> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.cronNeedsFiveFields",
                format!("Cron expression must have 5 fields (minute hour day month weekday): {expr}"),
            )
            .param("expr", expr)
            .into());
        }
        let (minute, _) = field(parts[0], 0, 59)?;
        let (hour, _) = field(parts[1], 0, 23)?;
        let (dom, dom_any) = field(parts[2], 1, 31)?;
        let (month, _) = field(parts[3], 1, 12)?;
        let (mut dow, dow_any) = field(parts[4], 0, 7)?;
        if dow[7] {
            dow[0] = true;
            dow[7] = false;
        }
        let has_valid_date =
            !dow_any || (1usize..=12).any(|m| month[m] && (1..=max_days_in_month(m)).any(|d| dom[d]));
        if !has_valid_date {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "connector.cronInvalidValue",
                format!("Cron expression has no valid calendar day for day/month fields: {expr}"),
            )
            .param("part", expr)
            .into());
        }
        Ok(Cron {
            minute,
            hour,
            dom,
            month,
            dow,
            dom_any,
            dow_any,
        })
    }

    fn day_matches(&self, t: &NaiveDateTime) -> bool {
        let dom = self.dom[t.day() as usize];
        let dow = self.dow[t.weekday().num_days_from_sunday() as usize];
        match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => dow,
            (false, true) => dom,
            (false, false) => dom || dow,
        }
    }

    pub fn next_naive(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut t = after.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
        let limit = after + Duration::days(366 * 4);
        while t < limit {
            if !self.month[t.month() as usize] {
                let (y, m) = if t.month() == 12 {
                    (t.year() + 1, 1)
                } else {
                    (t.year(), t.month() + 1)
                };
                t = chrono::NaiveDate::from_ymd_opt(y, m, 1)?.and_hms_opt(0, 0, 0)?;
                continue;
            }
            if !self.day_matches(&t) {
                t = (t.date() + Duration::days(1)).and_hms_opt(0, 0, 0)?;
                continue;
            }
            if !self.hour[t.hour() as usize] {
                t = t.with_minute(0)? + Duration::hours(1);
                continue;
            }
            if !self.minute[t.minute() as usize] {
                t += Duration::minutes(1);
                continue;
            }
            return Some(t);
        }
        None
    }

    fn next_with<Tz: TimeZone>(
        &self,
        after: DateTime<Tz>,
        resolve: impl Fn(&NaiveDateTime) -> chrono::LocalResult<DateTime<Tz>>,
    ) -> Option<DateTime<Tz>> {
        let after_naive = after.naive_local();
        let mut t = after_naive;
        let mut best: Option<DateTime<Tz>> = None;
        // Allow up to 256 iterations so even a `* * * * *` schedule cleanly crosses
        // multi-hour spring-forward DST gaps without returning None.
        for _ in 0..256 {
            let n = self.next_naive(t)?;
            match resolve(&n) {
                chrono::LocalResult::Single(dt) if dt > after => {
                    best = Some(dt);
                    break;
                }
                chrono::LocalResult::Ambiguous(early, late) => {
                    if early > after {
                        best = Some(early);
                        break;
                    }
                    if late > after {
                        best = Some(late);
                        break;
                    }
                }
                _ => {}
            }
            t = n;
        }

        // When stepping across or inside a DST fall-back repeated hour (UTC offset decreases),
        // local wall-clock times <= `after_naive` repeat strictly AFTER `after` in the late offset.
        // Scan backward across the repeated window so `LocalResult::Ambiguous(_, late)` runs are not skipped.
        let after_off = after.offset().fix().local_minus_utc();
        let offset_decreased = best
            .as_ref()
            .map_or(true, |dt| dt.offset().fix().local_minus_utc() < after_off);
        let in_ambiguous = matches!(resolve(&after_naive), chrono::LocalResult::Ambiguous(_, _));
        if in_ambiguous || offset_decreased {
            let lookback_secs = best
                .as_ref()
                .map(|dt| i64::from(after_off.saturating_sub(dt.offset().fix().local_minus_utc())))
                .unwrap_or(0)
                .max(3 * 3600);
            let max_iters = ((lookback_secs / 60) + 16).clamp(256, 2048) as usize;
            let mut scan = after_naive - Duration::seconds(lookback_secs);
            for _ in 0..max_iters {
                let Some(n) = self.next_naive(scan) else {
                    break;
                };
                if n > after_naive {
                    break;
                }
                let cand = match resolve(&n) {
                    chrono::LocalResult::Ambiguous(_, late) if late > after => Some(late),
                    chrono::LocalResult::Single(dt) if dt > after => Some(dt),
                    _ => None,
                };
                if let Some(dt) = cand {
                    if best.as_ref().map_or(true, |b| dt < *b) {
                        best = Some(dt);
                    }
                }
                scan = n;
            }
        }

        best
    }

    pub fn next(&self, after: DateTime<Local>) -> Option<DateTime<Local>> {
        self.next_with(after, |n| Local.from_local_datetime(n))
    }

    /// Next trigger time strictly after `after_ms` (Unix ms) in host local time.
    pub fn next_ms(&self, after_ms: i64) -> Option<i64> {
        let after = DateTime::from_timestamp_millis(after_ms)?.with_timezone(&Local);
        self.next(after).map(|dt| dt.timestamp_millis())
    }

    /// Compute up to `count` upcoming trigger timestamps (Unix ms) strictly after `after_ms` in host local time.
    pub fn preview_ms(&self, after_ms: i64, count: usize) -> Vec<i64> {
        let mut out = Vec::with_capacity(count);
        let mut cursor = after_ms;
        for _ in 0..count {
            let Some(next) = self.next_ms(cursor) else {
                break;
            };
            out.push(next);
            cursor = next;
        }
        out
    }

    /// Minimum interval in seconds across the next `samples` consecutive runs starting after `after_ms`.
    pub fn min_gap_secs(&self, after_ms: i64, samples: usize) -> Option<i64> {
        let times = self.preview_ms(after_ms, samples.max(2));
        times
            .windows(2)
            .map(|w| (w[1] - w[0]) / 1000)
            .min()
    }
}

/// Format a Unix millisecond timestamp as RFC-3339 with the host's local UTC offset (seconds precision).
pub fn format_local_iso(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.with_timezone(&Local).to_rfc3339_opts(chrono::SecondsFormat::Secs, false))
}

/// Human-readable host local timezone label at `at_ms` (e.g. `UTC+08:00` or `Asia/Shanghai (UTC+08:00)`).
pub fn local_timezone_label(at_ms: i64) -> String {
    let dt = DateTime::from_timestamp_millis(at_ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&Local);
    let secs = dt.offset().fix().local_minus_utc();
    let sign = if secs >= 0 { '+' } else { '-' };
    let abs = secs.unsigned_abs();
    let hh = abs / 3600;
    let mm = (abs % 3600) / 60;
    let offset = format!("UTC{sign}{hh:02}:{mm:02}");
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim().trim_start_matches(':');
        if !tz.is_empty()
            && tz.len() <= 64
            && tz
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
            && tz != offset
        {
            return format!("{tz} ({offset})");
        }
    }
    offset
}

/// Parse an RFC-3339 timestamp (with timezone offset/`Z`) or a host-local wall-clock ISO timestamp
/// (`YYYY-MM-DDTHH:MM[:SS]` or `YYYY-MM-DD HH:MM[:SS]`) into Unix milliseconds.
pub fn parse_rfc3339_or_local_iso_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return match Local.from_local_datetime(&naive) {
                chrono::LocalResult::Single(dt) => Some(dt.timestamp_millis()),
                chrono::LocalResult::Ambiguous(early, _) => Some(early.timestamp_millis()),
                chrono::LocalResult::None => None,
            };
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn next_runs() {
        let c = Cron::parse("0 9 * * 1-5").unwrap();
        assert_eq!(c.next_naive(at("2026-11-07 10:00")), Some(at("2026-11-09 09:00")));
        assert_eq!(c.next_naive(at("2026-11-09 08:59")), Some(at("2026-11-09 09:00")));
        assert_eq!(c.next_naive(at("2026-11-09 09:00")), Some(at("2026-11-10 09:00")));
        let c = Cron::parse("*/15 * * * *").unwrap();
        assert_eq!(c.next_naive(at("2026-11-09 10:07")), Some(at("2026-11-09 10:15")));
        assert_eq!(Cron::parse("0 0 * * 7").unwrap(), Cron::parse("0 0 * * 0").unwrap());
    }

    #[test]
    fn bad_expressions() {
        for e in ["", "* * * *", "60 * * * *", "* * * * 8", "*/0 * * * *", "5-1 * * * *", "a * * * *"] {
            assert!(Cron::parse(e).is_err(), "{e}");
        }
    }

    #[test]
    fn rejects_impossible_calendar_dates_and_allows_feb_29() {
        for impossible in [
            "0 9 31 2 *",
            "0 9 30 2 *",
            "0 9 30-31 2 *",
            "0 9 31 4 *",
            "0 9 31 6 *",
            "0 9 31 9 *",
            "0 9 31 11 *",
            "0 9 31 4,6,9,11 *",
        ] {
            assert!(Cron::parse(impossible).is_err(), "expected error for {impossible}");
        }
        for valid in [
            "0 9 29 2 *",
            "0 9 28 2 *",
            "0 9 30 4 *",
            "0 9 31 1,4 *",
            "0 9 31 * *",
            "0 9 31 2 1",
            "0 9 31 4 0",
        ] {
            assert!(Cron::parse(valid).is_ok(), "expected ok for {valid}");
        }
        let feb29 = Cron::parse("0 9 29 2 *").unwrap();
        assert_eq!(feb29.next_naive(at("2028-02-28 10:00")), Some(at("2028-02-29 09:00")));

        // Vixie Cron OR semantics: when both dom and dow are restricted, dow still matches
        // every Monday in February even though Feb 31 does not exist.
        let feb_mon = Cron::parse("0 9 31 2 1").unwrap();
        assert_eq!(feb_mon.next_naive(at("2026-02-01 00:00")), Some(at("2026-02-02 09:00")));
        assert_eq!(feb_mon.next_naive(at("2026-02-02 09:00")), Some(at("2026-02-09 09:00")));
        assert_eq!(feb_mon.next_naive(at("2026-02-23 09:00")), Some(at("2027-02-01 09:00")));
    }

    #[test]
    fn large_step_does_not_overflow() {
        let c = Cron::parse("1/4294967295 * * * *").unwrap();
        assert_eq!(c.next_naive(at("2026-11-09 10:00")), Some(at("2026-11-09 10:01")));
        assert_eq!(c.next_naive(at("2026-11-09 10:01")), Some(at("2026-11-09 11:01")));
    }

    #[test]
    fn dst_spring_forward_gap_crosses_60_minutes() {
        // Simulate 02:00..02:59 missing (spring forward from -05:00 to -04:00)
        let std_off = FixedOffset::west_opt(5 * 3600).unwrap();
        let dst_off = FixedOffset::west_opt(4 * 3600).unwrap();
        let gap_start = at("2026-03-08 02:00");
        let gap_end = at("2026-03-08 03:00");
        let resolve = |n: &NaiveDateTime| -> chrono::LocalResult<DateTime<FixedOffset>> {
            if *n >= gap_start && *n < gap_end {
                chrono::LocalResult::None
            } else if *n < gap_start {
                std_off.from_local_datetime(n)
            } else {
                dst_off.from_local_datetime(n)
            }
        };
        let c = Cron::parse("* * * * *").unwrap();
        let after = std_off.from_local_datetime(&at("2026-03-08 01:59")).unwrap();
        let next = c.next_with(after, resolve).expect("must cross 60-minute DST gap");
        assert_eq!(next, dst_off.from_local_datetime(&at("2026-03-08 03:00")).unwrap());
        assert!(next > after);
    }

    #[test]
    fn dst_fall_back_ambiguous_hour_always_strictly_advances() {
        // Simulate 01:00..01:59 occurring twice (early = -04:00, late = -05:00)
        let early_off = FixedOffset::west_opt(4 * 3600).unwrap();
        let late_off = FixedOffset::west_opt(5 * 3600).unwrap();
        let amb_start = at("2026-11-01 01:00");
        let amb_end = at("2026-11-01 02:00");
        let resolve = |n: &NaiveDateTime| -> chrono::LocalResult<DateTime<FixedOffset>> {
            if *n >= amb_start && *n < amb_end {
                let e = early_off.from_local_datetime(n).single().unwrap();
                let l = late_off.from_local_datetime(n).single().unwrap();
                chrono::LocalResult::Ambiguous(e, l)
            } else if *n < amb_start {
                early_off.from_local_datetime(n)
            } else {
                late_off.from_local_datetime(n)
            }
        };
        let c = Cron::parse("* * * * *").unwrap();
        // During the SECOND (late) occurrence of 01:30, next must be 01:31 late, NOT 01:31 early
        let after_late = late_off.from_local_datetime(&at("2026-11-01 01:30")).unwrap();
        let next_late = c.next_with(after_late, resolve).expect("must find late occurrence");
        assert_eq!(next_late, late_off.from_local_datetime(&at("2026-11-01 01:31")).unwrap());
        assert!(next_late > after_late);

        // During the FIRST (early) occurrence of 01:30, next is 01:31 early
        let after_early = early_off.from_local_datetime(&at("2026-11-01 01:30")).unwrap();
        let next_early = c.next_with(after_early, resolve).expect("must find early occurrence");
        assert_eq!(next_early, early_off.from_local_datetime(&at("2026-11-01 01:31")).unwrap());
        assert!(next_early > after_early);

        // At 01:59 early (final minute before fall-back), next must be 01:00 late, NOT 02:00!
        let end_early = early_off.from_local_datetime(&at("2026-11-01 01:59")).unwrap();
        let start_late = c.next_with(end_early, resolve).expect("must enter late repeated hour");
        assert_eq!(start_late, late_off.from_local_datetime(&at("2026-11-01 01:00")).unwrap());
        assert_eq!((start_late - end_early).num_minutes(), 1);

        // Fixed-time schedule inside repeated hour (01:30) fires for BOTH early and late occurrences
        let c_0130 = Cron::parse("30 1 * * *").unwrap();
        let first = c_0130
            .next_with(early_off.from_local_datetime(&at("2026-11-01 00:00")).unwrap(), resolve)
            .unwrap();
        assert_eq!(first, early_off.from_local_datetime(&at("2026-11-01 01:30")).unwrap());
        let second = c_0130.next_with(first, resolve).unwrap();
        assert_eq!(second, late_off.from_local_datetime(&at("2026-11-01 01:30")).unwrap());
        let third = c_0130.next_with(second, resolve).unwrap();
        assert_eq!(third, late_off.from_local_datetime(&at("2026-11-02 01:30")).unwrap());
    }

    #[test]
    fn preview_min_gap_iso_and_tz_helpers() {
        let base_ms = 1_766_480_000_000i64;
        let c = Cron::parse("*/15 * * * *").unwrap();
        let preview = c.preview_ms(base_ms, 3);
        assert_eq!(preview.len(), 3);
        assert!(preview[0] > base_ms && preview[1] > preview[0] && preview[2] > preview[1]);
        assert_eq!(c.min_gap_secs(base_ms, 6), Some(900));

        let iso = format_local_iso(preview[0]).expect("iso");
        assert_eq!(parse_rfc3339_or_local_iso_ms(&iso), Some(preview[0]));
        assert!(parse_rfc3339_or_local_iso_ms("2026-12-23T09:00").is_some());
        assert!(parse_rfc3339_or_local_iso_ms("not-a-date").is_none());
        let tz = local_timezone_label(base_ms);
        assert!(tz.contains("UTC"), "{tz}");
    }
}
