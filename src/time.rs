use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The local (year, 0-based month, day) of an epoch time.
pub(crate) fn local_date(epoch: u64) -> (i32, i32, i32) {
    let secs = epoch as libc::time_t;
    // SAFETY: localtime_r writes only into the tm given.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    (tm.tm_year + 1900, tm.tm_mon, tm.tm_mday)
}

/// An RFC 3339 UTC time, "2026-12-03T12:42:51Z", as agy reports resets.
pub fn utc_epoch(text: &str) -> Option<u64> {
    let (date, time) = text.trim_end_matches('Z').split_once('T')?;
    let mut date = date.split('-').map(|p| p.parse::<i32>());
    let mut time = time.split(['.', ':']).map(|p| p.parse::<i32>());
    // SAFETY: an all-zero tm is valid, and timegm only reads and normalizes it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = date.next()?.ok()? - 1900;
    tm.tm_mon = date.next()?.ok()? - 1;
    tm.tm_mday = date.next()?.ok()?;
    tm.tm_hour = time.next()?.ok()?;
    tm.tm_min = time.next()?.ok()?;
    tm.tm_sec = time.next()?.ok()?;
    u64::try_from(unsafe { libc::timegm(&mut tm) }).ok()
}

#[cfg(test)]
pub fn local_epoch_for_tests(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> u64 {
    local_epoch(year, month, day, hour, minute).unwrap()
}

pub(crate) fn local_epoch(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> Option<u64> {
    // SAFETY: an all-zero tm is valid, and mktime only reads and normalizes it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_isdst = -1;
    let epoch = unsafe { libc::mktime(&mut tm) };
    u64::try_from(epoch).ok()
}

/// This machine's time zone name ("America/New_York"), as the C library finds
/// it: from $TZ, or else from where /etc/localtime links into the zoneinfo
/// database. None when it can't tell.
pub(crate) fn local_zone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        return Some(tz.trim_start_matches(':').to_string()).filter(|z| !z.is_empty());
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_string_lossy();
    target.split_once("zoneinfo/").map(|(_, zone)| zone.to_string())
}

/// "2026-11-28 00:43:07", for log lines.
pub fn local_timestamp(epoch: u64) -> String {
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
    let secs = epoch as libc::time_t;
    // SAFETY: localtime_r, gmtime_r and strftime write only into the buffers given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if utc {
            libc::gmtime_r(&secs, &mut tm);
        } else {
            libc::localtime_r(&secs, &mut tm);
        }
        let mut buf = [0u8; 64];
        let len = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..len]).into_owned()
    }
}
