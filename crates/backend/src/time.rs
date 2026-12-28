use brigade_domain::vars::Env;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub const DAY_SECS: u64 = 24 * 60 * 60;

/// The time in epoch seconds. Settings holds the one brigade runs on, so tests
/// can set the time its rules see.
pub trait Clock: fmt::Debug + Send + Sync {
    fn now(&self) -> u64;
}

#[derive(Debug)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        #[expect(clippy::disallowed_methods, reason = "this is the clock settings.now() reads")]
        let now = SystemTime::now();
        now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
    }
}

/// The local (year, 0-based month, day) of an epoch time.
pub(crate) fn local_date(epoch: u64) -> (i32, i32, i32) {
    let tm = broken_down(epoch, false);
    (tm.tm_year.saturating_add(1900), tm.tm_mon, tm.tm_mday)
}

fn broken_down(epoch: u64, utc: bool) -> libc::tm {
    // The seconds' type is left to localtime_r's signature: libc deprecates
    // naming `time_t` on musl, whose width it plans to change.
    let secs = epoch.try_into().unwrap_or_default();
    // SAFETY: localtime_r and gmtime_r write only into the tm given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if utc {
            libc::gmtime_r(&secs, &mut tm);
        } else {
            libc::localtime_r(&secs, &mut tm);
        }
        tm
    }
}

/// An RFC 3339 UTC time, "2026-12-03T12:42:51Z", as agy reports resets. One
/// with an offset instead of the `Z` isn't read.
pub fn utc_epoch(text: &str) -> Option<u64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.split('-').map(|p| p.parse::<i32>());
    let mut time = time.split(['.', ':']).map(|p| p.parse::<i32>());
    // SAFETY: an all-zero tm is valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = date.next()?.ok()?.checked_sub(1900)?;
    tm.tm_mon = date.next()?.ok()?.checked_sub(1)?;
    tm.tm_mday = date.next()?.ok()?;
    tm.tm_hour = time.next()?.ok()?;
    tm.tm_min = time.next()?.ok()?;
    tm.tm_sec = time.next()?.ok()?;
    // SAFETY: timegm only reads and normalizes the tm given.
    u64::try_from(unsafe { libc::timegm(&mut tm) }).ok()
}

/// The next time the local clock reads `hour:minute`, at `now` or after. The
/// next day's comes from the calendar, since adding a day's seconds lands an
/// hour off across a DST change.
pub fn next_local(hour: i32, minute: i32, now: u64) -> Option<u64> {
    let (year, month, day) = local_date(now);
    let today = local_epoch(year, month, day, hour, minute)?;
    if today >= now {
        Some(today)
    } else {
        local_epoch(year, month, day.checked_add(1)?, hour, minute)
    }
}

/// The epoch time of a local one, whose `month` counts from 0.
pub(crate) fn local_epoch(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> Option<u64> {
    // SAFETY: an all-zero tm is valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year.checked_sub(1900)?;
    tm.tm_mon = month;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_isdst = -1;
    // SAFETY: mktime only reads and normalizes the tm given.
    let epoch = unsafe { libc::mktime(&mut tm) };
    u64::try_from(epoch).ok()
}

/// This machine's time zone name ("America/New_York"), as the C library finds
/// it: from $TZ, or else from where /etc/localtime links into the zoneinfo
/// database. None when it can't tell.
pub fn system_zone(env: &Env) -> Option<String> {
    if let Some(tz) = env.var("TZ") {
        return Some(tz.trim_start_matches(':').to_string()).filter(|z| !z.is_empty());
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_string_lossy();
    target.split_once("zoneinfo/").map(|(_, zone)| zone.to_string())
}

/// Has the C library read local times by the user's zone when $TZ names its
/// summer time but not when that starts, as `EST5EDT` does. musl then keeps
/// summer time all year, where other C libraries take the US dates. For `main`,
/// before any other thread starts and once `env` is read: what brigade starts
/// gets the user's own $TZ (`Settings::own_zone`).
pub fn settle_zone(env: &Env) {
    if let Some(zone) = env.var("TZ").and_then(with_us_dates) {
        #[expect(
            clippy::disallowed_methods,
            reason = "the C library reads its zone from nowhere else"
        )]
        // SAFETY: no other thread is there to read the environment.
        unsafe {
            std::env::set_var("TZ", zone);
        }
    }
}

/// A POSIX zone that names its summer time without its dates, with the US ones.
fn with_us_dates(zone: &str) -> Option<String> {
    let summer = after_offset(after_name(zone)?)?;
    let rest = after_name(summer)?;
    after_offset(rest)
        .unwrap_or(rest)
        .is_empty()
        .then(|| format!("{zone},M3.2.0,M11.1.0"))
}

fn after_name(zone: &str) -> Option<&str> {
    if let Some(quoted) = zone.strip_prefix('<') {
        return quoted.split_once('>').map(|(_, rest)| rest);
    }
    let rest = zone.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    (rest.len() < zone.len()).then_some(rest)
}

fn after_offset(zone: &str) -> Option<&str> {
    let hours = zone.strip_prefix(['+', '-']).unwrap_or(zone);
    let rest = hours.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':');
    (rest.len() < hours.len()).then_some(rest)
}

/// "2026-11-28 00:43:07", for log lines.
pub(crate) fn local_timestamp(epoch: u64) -> String {
    format_time(epoch, c"%Y-%m-%d %H:%M:%S", false)
}

/// A time as the user's clock shows it: "2026-11-27 00:09 EST".
pub fn local_time(epoch: u64) -> String {
    format_time(epoch, c"%Y-%m-%d %H:%M %Z", false)
}

/// ISO 8601 in UTC, as MCP's event timestamps are.
pub fn utc_timestamp(epoch: u64) -> String {
    format_time(epoch, c"%Y-%m-%dT%H:%M:%SZ", true)
}

fn format_time(epoch: u64, format: &std::ffi::CStr, utc: bool) -> String {
    let tm = broken_down(epoch, utc);
    let mut buf = [0u8; 64];
    // SAFETY: strftime writes at most buf.len() bytes into buf.
    let len = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm) };
    String::from_utf8_lossy(buf.get(..len).unwrap_or_default()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_time_comes_round_at_that_very_second_not_a_day_later() {
        let nine = local_epoch(2026, 10, 27, 9, 0).unwrap();
        assert_eq!(next_local(9, 0, nine), Some(nine));
        assert_eq!(next_local(9, 0, nine + 1), local_epoch(2026, 10, 28, 9, 0));
    }

    #[test]
    fn only_a_zone_that_leaves_out_when_summer_time_starts_is_given_dates() {
        for zone in ["EST5EDT", "CET-1CEST", "NZST-12:00NZDT-13:00", "<-03>3<-02>"] {
            assert_eq!(with_us_dates(zone), Some(format!("{zone},M3.2.0,M11.1.0")));
        }
        for zone in [
            "",
            "UTC",
            "EST5",
            "GMT0",
            "EST5EDT,M3.2.0,M11.1.0",
            "America/New_York",
            "Etc/GMT+5",
            ":EST5EDT",
            "/etc/localtime",
        ] {
            assert_eq!(with_us_dates(zone), None, "{zone}");
        }
    }

    #[test]
    fn reads_agys_utc_reset_times() {
        assert_eq!(utc_epoch("2026-12-03T12:42:51Z"), Some(1_796_301_771));
        assert_eq!(
            utc_epoch("2026-12-03T12:42:51.5-05:00"),
            None,
            "that's five hours later"
        );
    }
}
