//! Its own test binary, so it can set the zone before anything reads local time.

use brigade::invocation::{claude_reset, codex_reset};
use brigade::time::{next_local, utc_epoch};

unsafe extern "C" {
    /// Rereads TZ into the C library's zone, which `next_local` converts in.
    fn tzset();
}

#[test]
#[expect(clippy::disallowed_methods, reason = "it changes the zone, before anything reads it")]
fn a_clock_time_already_past_is_the_same_clock_time_on_the_next_day_across_a_dst_change() {
    // SAFETY: the only test in this binary, so no other thread reads the
    // environment or the C library's zone meanwhile.
    unsafe {
        std::env::set_var("TZ", "America/New_York");
        tzset();
    }
    let at = |utc: &str| utc_epoch(utc).unwrap();

    // 10:00 EST on the day before clocks go forward, and 10:00 EDT on the day
    // before they go back: 9:00 is 9:00 tomorrow, in tomorrow's offset.
    for (now, tomorrow) in [
        (at("2026-03-07T15:00:00Z"), at("2026-03-08T13:00:00Z")),
        (at("2026-10-31T14:00:00Z"), at("2026-11-01T14:00:00Z")),
    ] {
        assert_eq!(next_local(9, 0, now), Some(tomorrow));
        assert_eq!(claude_reset("9am", now, None), Some(tomorrow));
        assert_eq!(codex_reset("try again at 9:00 AM.", now), Some(tomorrow));
    }
}
