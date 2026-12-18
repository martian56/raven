//! IANA time zones for std.time, backed by chrono-tz.
//!
//! A zone crosses the C ABI as its name. An empty name means a fixed UTC
//! offset, passed separately in seconds.

use std::cell::RefCell;
use std::fmt::Write;

use chrono::{DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc};
use chrono_tz::{OffsetComponents, Tz};

use crate::{env_name, object, time_clear_error, time_set_error};

thread_local! {
    // The zone name and UTC offset (seconds) of the last `raven_tz_parse`.
    static PARSED: RefCell<(String, i64)> = const { RefCell::new((String::new(), 0)) };
}

fn out(s: &str) -> *mut object::String {
    object::raven_string_from_bytes(s.as_ptr(), s.len())
}

fn lookup(name: &str) -> Option<Tz> {
    name.parse::<Tz>().ok()
}

fn zone_arg(name: *const object::String) -> Tz {
    env_name(name).and_then(lookup).unwrap_or(Tz::UTC)
}

fn utc_at(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

fn naive_local(secs: i64) -> Option<NaiveDateTime> {
    DateTime::from_timestamp(secs, 0).map(|d| d.naive_utc())
}

pub(crate) fn offset_seconds(tz: Tz, utc_secs: i64) -> i64 {
    let at = naive_local(utc_secs).unwrap_or_default();
    i64::from(tz.offset_from_utc_datetime(&at).fix().local_minus_utc())
}

/// How a wall-clock time reads in `tz`: 0 when it names one instant, 1 when
/// it falls in a fold (clocks went back, so it happens twice), 2 when it
/// falls in a gap (clocks went forward, so it never happens).
pub(crate) fn local_kind(tz: Tz, local_secs: i64) -> i64 {
    match naive_local(local_secs).map(|n| tz.from_local_datetime(&n)) {
        Some(LocalResult::Single(_)) | None => 0,
        Some(LocalResult::Ambiguous(_, _)) => 1,
        Some(LocalResult::None) => 2,
    }
}

/// The UTC seconds of wall-clock `local_secs` in `tz`, following Python's
/// `fold`. In a fold, 0 picks the first occurrence and 1 the second. In a
/// gap, 0 reads the time with the offset from before the transition (so
/// 02:30 in a spring-forward gap becomes 03:30) and 1 with the offset from
/// after it (01:30).
pub(crate) fn resolve(tz: Tz, local_secs: i64, fold: i64) -> i64 {
    let Some(naive) = naive_local(local_secs) else {
        return local_secs;
    };
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => dt.timestamp(),
        LocalResult::Ambiguous(first, second) => {
            if fold == 0 {
                first.timestamp()
            } else {
                second.timestamp()
            }
        }
        LocalResult::None => {
            let (before, after) = gap_offsets(tz, local_secs);
            local_secs - if fold == 0 { before } else { after }
        }
    }
}

// The offsets on either side of the transition that skips `local_secs`.
// Wall-clock time t + offset(t) only rises across a gap, so the transition
// is the first instant whose wall clock passes `local_secs`.
fn gap_offsets(tz: Tz, local_secs: i64) -> (i64, i64) {
    let mut lo = local_secs - 2 * 86400;
    let mut hi = local_secs + 2 * 86400;
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if mid + offset_seconds(tz, mid) > local_secs {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    (offset_seconds(tz, lo), offset_seconds(tz, hi))
}

fn write_fallible(f: impl std::fmt::Display) -> String {
    // A bad directive fails the Display impl; `to_string` would panic.
    let mut s = String::new();
    if write!(s, "{f}").is_err() {
        s.clear();
    }
    s
}

pub(crate) fn format(ms: i64, zone: &str, offset_secs: i64, pattern: &str) -> String {
    let at = utc_at(ms);
    if !zone.is_empty() {
        let tz = lookup(zone).unwrap_or(Tz::UTC);
        return write_fallible(at.with_timezone(&tz).format(pattern));
    }
    if offset_secs == 0 {
        return write_fallible(at.format(pattern));
    }
    match FixedOffset::east_opt(offset_secs as i32) {
        Some(off) => write_fallible(at.with_timezone(&off).format(pattern)),
        None => String::new(),
    }
}

fn naive_parse(text: &str, pattern: &str) -> Result<NaiveDateTime, String> {
    match NaiveDateTime::parse_from_str(text, pattern) {
        Ok(dt) => Ok(dt),
        Err(e) => NaiveDate::parse_from_str(text, pattern)
            .map(|d| d.and_time(chrono::NaiveTime::MIN))
            .map_err(|_| e.to_string()),
    }
}

// Milliseconds of `text` read with `pattern`: an offset (`%z`) in the text
// wins, otherwise the wall clock is resolved in `tz` (fold 0).
fn parse_with(text: &str, pattern: &str, tz: Option<Tz>) -> Result<(i64, i64), String> {
    if let Ok(dt) = DateTime::parse_from_str(text, pattern) {
        return Ok((
            dt.timestamp_millis(),
            i64::from(dt.offset().local_minus_utc()),
        ));
    }
    let naive = naive_parse(text, pattern)?;
    let local = naive.and_utc();
    let frac = local.timestamp_subsec_millis() as i64;
    match tz {
        Some(tz) => {
            let secs = resolve(tz, local.timestamp(), 0);
            Ok((secs * 1000 + frac, offset_seconds(tz, secs)))
        }
        None => Ok((local.timestamp_millis(), 0)),
    }
}

fn is_zone_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '+' | '-')
}

/// Parse `text` by a strftime `pattern` that may hold `%Z`, an IANA zone
/// name such as `Europe/Berlin`. Returns (Unix milliseconds, zone name,
/// offset seconds); the zone name is empty for a fixed offset. A text
/// without `%z` or `%Z` is wall-clock time in `default_zone` (empty: UTC).
pub(crate) fn parse(
    text: &str,
    pattern: &str,
    default_zone: &str,
) -> Result<(i64, String, i64), String> {
    if let Some(at) = pattern.find("%Z") {
        let rest_pattern = format!("{}{}", &pattern[..at], &pattern[at + 2..]);
        let mut last_err = format!("no known time zone name in `{text}`");
        for (i, c) in text.char_indices() {
            if !is_zone_char(c) || (i > 0 && text[..i].ends_with(is_zone_char)) {
                continue;
            }
            let run = text[i..]
                .find(|c: char| !is_zone_char(c))
                .map_or(text.len(), |n| i + n);
            let Some(tz) = lookup(&text[i..run]) else {
                continue;
            };
            let rest = format!("{}{}", &text[..i], &text[run..]);
            match parse_with(&rest, &rest_pattern, Some(tz)) {
                Ok((ms, _)) => {
                    return Ok((
                        ms,
                        tz.name().to_string(),
                        offset_seconds(tz, ms.div_euclid(1000)),
                    ));
                }
                Err(e) => last_err = e,
            }
        }
        return Err(last_err);
    }
    if default_zone.is_empty() {
        let (ms, off) = parse_with(text, pattern, None)?;
        return Ok((ms, String::new(), off));
    }
    let tz = lookup(default_zone).ok_or_else(|| format!("unknown time zone `{default_zone}`"))?;
    if let Ok(dt) = DateTime::parse_from_str(text, pattern) {
        return Ok((
            dt.timestamp_millis(),
            String::new(),
            i64::from(dt.offset().local_minus_utc()),
        ));
    }
    let (ms, off) = parse_with(text, pattern, Some(tz))?;
    Ok((ms, tz.name().to_string(), off))
}

/// The canonical name of zone `name`, or the empty string with the time
/// error set when the zone database has no such zone.
#[no_mangle]
pub extern "C" fn raven_tz_check(name: *const object::String) -> *mut object::String {
    let n = env_name(name).unwrap_or("");
    match lookup(n) {
        Some(tz) => {
            time_clear_error();
            out(tz.name())
        }
        None => {
            time_set_error(format!("unknown time zone `{n}`"));
            out("")
        }
    }
}

/// The machine's IANA zone name, or `UTC` when it cannot be determined.
#[no_mangle]
pub extern "C" fn raven_tz_local() -> *mut object::String {
    let name = iana_time_zone::get_timezone()
        .ok()
        .and_then(|n| lookup(&n))
        .map_or("UTC", |tz| tz.name());
    out(name)
}

/// Every zone name in the bundled database, one per line.
#[no_mangle]
pub extern "C" fn raven_tz_available() -> *mut object::String {
    let names: Vec<&str> = chrono_tz::TZ_VARIANTS.iter().map(|tz| tz.name()).collect();
    out(&names.join("\n"))
}

/// The UTC offset of zone `name`, in seconds, at Unix milliseconds `ms`.
#[no_mangle]
pub extern "C" fn raven_tz_offset(name: *const object::String, ms: i64) -> i64 {
    offset_seconds(zone_arg(name), ms.div_euclid(1000))
}

/// The daylight saving part of the offset of zone `name` at `ms`, in seconds.
#[no_mangle]
pub extern "C" fn raven_tz_dst(name: *const object::String, ms: i64) -> i64 {
    let tz = zone_arg(name);
    tz.offset_from_utc_datetime(&utc_at(ms).naive_utc())
        .dst_offset()
        .num_seconds()
}

/// See [`local_kind`].
#[no_mangle]
pub extern "C" fn raven_tz_local_kind(name: *const object::String, local_secs: i64) -> i64 {
    local_kind(zone_arg(name), local_secs)
}

/// See [`resolve`].
#[no_mangle]
pub extern "C" fn raven_tz_resolve(name: *const object::String, local_secs: i64, fold: i64) -> i64 {
    resolve(zone_arg(name), local_secs, fold)
}

/// Format Unix milliseconds `ms` with a strftime pattern in zone `zone`, or
/// at the fixed `offset_secs` when `zone` is empty. `%Z` is the zone's
/// abbreviation (`CEST`) and `%z` its offset. A bad pattern gives "".
#[no_mangle]
pub extern "C" fn raven_tz_format(
    ms: i64,
    zone: *const object::String,
    offset_secs: i64,
    pattern: *const object::String,
) -> *mut object::String {
    let text = match env_name(pattern) {
        Some(p) => format(ms, env_name(zone).unwrap_or(""), offset_secs, p),
        None => String::new(),
    };
    out(&text)
}

/// See [`parse`]. Returns the milliseconds and leaves the zone name and the
/// offset for `raven_tz_parsed_zone` and `raven_tz_parsed_offset`. On
/// failure sets the time error and returns 0.
#[no_mangle]
pub extern "C" fn raven_tz_parse(
    text: *const object::String,
    pattern: *const object::String,
    default_zone: *const object::String,
) -> i64 {
    let parsed = match (env_name(text), env_name(pattern)) {
        (Some(t), Some(p)) => parse(t, p, env_name(default_zone).unwrap_or("")),
        _ => Err("text or pattern is not valid UTF-8".to_string()),
    };
    match parsed {
        Ok((ms, zone, offset)) => {
            time_clear_error();
            PARSED.with(|p| *p.borrow_mut() = (zone, offset));
            ms
        }
        Err(msg) => {
            time_set_error(msg);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_tz_parsed_zone() -> *mut object::String {
    PARSED.with(|p| out(&p.borrow().0))
}

#[no_mangle]
pub extern "C" fn raven_tz_parsed_offset() -> i64 {
    PARSED.with(|p| p.borrow().1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    const BERLIN: Tz = Tz::Europe__Berlin;

    #[test]
    fn offsets_follow_daylight_saving() {
        assert_eq!(offset_seconds(BERLIN, secs(2024, 1, 15, 12, 0)), 3600);
        assert_eq!(offset_seconds(BERLIN, secs(2024, 7, 15, 12, 0)), 7200);
        assert_eq!(
            offset_seconds(Tz::America__New_York, secs(2024, 7, 15, 12, 0)),
            -4 * 3600
        );
        assert_eq!(
            offset_seconds(Tz::Asia__Kolkata, secs(2024, 7, 15, 12, 0)),
            19800
        );
    }

    #[test]
    fn gap_resolves_like_python_fold() {
        // Berlin skips 02:00..03:00 on 2024-03-31 (01:00 UTC).
        let l = secs(2024, 3, 31, 2, 30);
        assert_eq!(local_kind(BERLIN, l), 2);
        assert_eq!(resolve(BERLIN, l, 0), secs(2024, 3, 31, 1, 30));
        assert_eq!(resolve(BERLIN, l, 1), secs(2024, 3, 31, 0, 30));
    }

    #[test]
    fn fold_picks_first_or_second_occurrence() {
        // Berlin repeats 02:00..03:00 on 2024-10-27.
        let l = secs(2024, 10, 27, 2, 30);
        assert_eq!(local_kind(BERLIN, l), 1);
        assert_eq!(resolve(BERLIN, l, 0), secs(2024, 10, 27, 0, 30));
        assert_eq!(resolve(BERLIN, l, 1), secs(2024, 10, 27, 1, 30));
        assert_eq!(local_kind(BERLIN, secs(2024, 10, 27, 12, 0)), 0);
    }

    #[test]
    fn formats_abbreviation_and_offset() {
        let ms = secs(2024, 7, 1, 10, 0) * 1000;
        assert_eq!(
            format(ms, "Europe/Berlin", 0, "%H:%M %Z %z"),
            "12:00 CEST +0200"
        );
        assert_eq!(format(ms, "", 0, "%H:%M %Z"), "10:00 UTC");
        assert_eq!(format(ms, "", 5400, "%H:%M %z"), "11:30 +0130");
        assert_eq!(format(ms, "Europe/Berlin", 0, "%Q"), "");
    }

    #[test]
    fn parses_named_zones() {
        let (ms, zone, off) =
            parse("2024-07-01 12:00 Europe/Berlin", "%Y-%m-%d %H:%M %Z", "").unwrap();
        assert_eq!(ms, secs(2024, 7, 1, 10, 0) * 1000);
        assert_eq!(zone, "Europe/Berlin");
        assert_eq!(off, 7200);

        let (ms, zone, _) =
            parse("America/New_York 2024-01-02 09:15", "%Z %Y-%m-%d %H:%M", "").unwrap();
        assert_eq!(ms, secs(2024, 1, 2, 14, 15) * 1000);
        assert_eq!(zone, "America/New_York");

        assert!(parse("2024-07-01 12:00 Mars/Base", "%Y-%m-%d %H:%M %Z", "").is_err());
    }

    #[test]
    fn parses_wall_clock_in_default_zone() {
        let (ms, zone, off) = parse("2024-01-15 08:00", "%Y-%m-%d %H:%M", "Asia/Tokyo").unwrap();
        assert_eq!(ms, secs(2024, 1, 14, 23, 0) * 1000);
        assert_eq!(zone, "Asia/Tokyo");
        assert_eq!(off, 9 * 3600);

        let (ms, zone, off) =
            parse("2024-01-15 08:00 +0100", "%Y-%m-%d %H:%M %z", "Asia/Tokyo").unwrap();
        assert_eq!(ms, secs(2024, 1, 15, 7, 0) * 1000);
        assert_eq!(zone, "");
        assert_eq!(off, 3600);

        let (ms, zone, off) = parse("2024-01-15", "%Y-%m-%d", "").unwrap();
        assert_eq!(ms, secs(2024, 1, 15, 0, 0) * 1000);
        assert_eq!((zone.as_str(), off), ("", 0));
    }
}
