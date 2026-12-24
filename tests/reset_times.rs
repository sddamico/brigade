//! Reset times as the harnesses word them, read in one time zone after
//! another. Its own test binary, so nothing else reads local time while a test
//! changes the zone. Read too early, brigade tries an account that is still
//! limited; too late, it leaves one idle that isn't.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    reason = "the times a test generates are far from any limit, and local_time writes them in ASCII"
)]

use brigade_backend::invocation::{HarnessLimit, Output, ParseFailure, claude_reset, parse};
use brigade_backend::time::{local_time, next_local, utc_epoch, utc_timestamp};
use brigade_domain::harness::{BuiltIn, Harness};
use proptest::prelude::*;
use proptest::test_runner::{FileFailurePersistence, TestRunner};
use serde_json::json;
use std::sync::{Mutex, PoisonError};

unsafe extern "C" {
    /// Rereads TZ into the C library's zone, which brigade reads local times in.
    fn tzset();
}

/// Runs `test` with `zone` as the machine's.
#[expect(clippy::disallowed_methods, reason = "it changes the zone")]
fn in_zone(zone: &str, test: impl FnOnce()) {
    static ZONE: Mutex<()> = Mutex::new(());
    let _held = ZONE.lock().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: the C library reads the environment only for local times, which
    // every test in this binary reads in here, one at a time.
    unsafe {
        std::env::set_var("TZ", zone);
        tzset();
    }
    test();
}

/// With and without clock changes, ahead of UTC and behind it, on the half
/// hour, and changing by half an hour.
const ZONES: [&str; 6] = [
    "America/New_York",
    "Europe/London",
    "Asia/Kolkata",
    "Australia/Lord_Howe",
    "Pacific/Auckland",
    "UTC",
];

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// 2026 to 2037.
fn now() -> impl Strategy<Value = u64> {
    1_767_225_600..2_145_916_800_u64
}

/// Checks `rule` in every zone, on what `cases` makes.
fn holds_everywhere<S: Strategy>(cases: S, rule: impl Fn(&str, S::Value) -> Result<(), TestCaseError>) {
    for zone in ZONES {
        in_zone(zone, || {
            let mut runner = TestRunner::new(ProptestConfig {
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                    "tests/proptest-regressions/reset_times.txt",
                ))),
                ..ProptestConfig::default()
            });
            if let Err(failure) = runner.run(&cases, |case| rule(zone, case)) {
                panic!("in {zone}: {failure}");
            }
        });
    }
}

/// A minute as the clock and calendar show it.
struct Shown {
    year: String,
    month: &'static str,
    day: u32,
    /// "3:05"
    clock: String,
    pm: bool,
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn shown(at: u64) -> Shown {
    let text = local_time(at);
    let number = |range: std::ops::Range<usize>| text[range].parse::<u32>().unwrap();
    let (month, hour) = (usize::try_from(number(5..7)).unwrap(), number(11..13));
    Shown {
        year: text[..4].into(),
        month: MONTHS[month - 1],
        day: number(8..10),
        clock: format!("{}:{}", (hour + 11) % 12 + 1, &text[14..16]),
        pm: hour >= 12,
    }
}

impl Shown {
    /// "3:05pm", and "3pm" on the hour.
    fn claude_clock(&self) -> String {
        let meridiem = if self.pm { "pm" } else { "am" };
        format!("{}{meridiem}", self.clock.trim_end_matches(":00"))
    }

    /// "3:05 PM."
    fn codex_clock(&self) -> String {
        format!("{} {}.", self.clock, if self.pm { "PM" } else { "AM" })
    }

    /// "Nov 28th, 2026"
    fn codex_date(&self) -> String {
        let suffix = match self.day {
            1 | 21 | 31 => "st",
            2 | 22 => "nd",
            3 | 23 => "rd",
            _ => "th",
        };
        format!("{} {}{suffix}, {}", self.month, self.day, self.year)
    }
}

/// When a Codex limit resets that says to try again at `when`, if that's still
/// to come.
fn codex_reset(when: &str, now: u64) -> Option<u64> {
    let message = format!("You’ve hit your usage limit. Visit https://example.com or try again at {when}");
    let output = Output {
        stdout: json!({"type": "turn.failed", "error": {"message": message}}).to_string(),
        stderr: String::new(),
        last_message: None,
        succeeded: false,
    };
    match parse(&Harness::BuiltIn(BuiltIn::Codex), &output, now, None).result {
        Err(ParseFailure::Limited(HarnessLimit { resets_at, .. })) => resets_at,
        other => panic!("expected a limit, got {other:?}"),
    }
}

/// Whether the clock shows `at`'s time twice, before and after it's put back.
/// The wording doesn't say which is meant, and in that hour brigade can read
/// the wrong one, or the next day's.
fn comes_twice(at: u64) -> bool {
    [HOUR / 2, HOUR].iter().any(|gap| {
        [at - gap, at + gap]
            .iter()
            .any(|other| local_time(*other)[..16] == local_time(at)[..16])
    })
}

#[test]
fn a_reset_worded_with_its_date_is_read_as_that_time() {
    // From an hour before now, as one read just after it passed is.
    holds_everywhere((now(), 0..8 * DAY), |zone, (now, ahead)| {
        let at = (now - HOUR + ahead) / MINUTE * MINUTE;
        prop_assume!(!comes_twice(at));
        let shown = shown(at);
        let claude = format!("{} {}, {} ({zone})", shown.month, shown.day, shown.claude_clock());
        prop_assert_eq!(
            claude_reset(&claude, now, Some(zone)),
            Some(at),
            "{} at {}",
            claude,
            local_time(now)
        );
        let codex = format!("{} {}", shown.codex_date(), shown.codex_clock());
        let to_come = Some(at).filter(|at| *at > now);
        prop_assert_eq!(codex_reset(&codex, now), to_come, "{} at {}", codex, local_time(now));
        Ok(())
    });
}

#[test]
fn a_reset_worded_as_a_clock_time_is_the_next_time_the_clock_shows_it() {
    // Within the shortest day, so the clock shows the time only once.
    holds_everywhere((now(), 1..23 * 60_u64), |zone, (now, minutes)| {
        let at = now / MINUTE * MINUTE + minutes * MINUTE;
        prop_assume!(!comes_twice(at));
        let shown = shown(at);
        let claude = format!("{} ({zone})", shown.claude_clock());
        prop_assert_eq!(
            claude_reset(&claude, now, Some(zone)),
            Some(at),
            "{} at {}",
            claude,
            local_time(now)
        );
        let codex = shown.codex_clock();
        prop_assert_eq!(codex_reset(&codex, now), Some(at), "{} at {}", codex, local_time(now));
        Ok(())
    });
}

#[test]
fn a_utc_time_is_read_as_that_time_whatever_the_machines_zone() {
    let fraction = prop::option::of("[0-9]{1,9}");
    let offset = prop::option::of((prop::sample::select(vec!['+', '-']), 0..24_u64, 0..60_u64));
    holds_everywhere((now(), fraction, offset), |_, (at, fraction, offset)| {
        let whole = utc_timestamp(at);
        let mut text = whole.trim_end_matches('Z').to_string();
        text.extend(fraction.map(|digits| format!(".{digits}")));
        match offset {
            None => prop_assert_eq!(utc_epoch(&format!("{text}Z")), Some(at), "{}", text),
            Some((sign, hours, minutes)) => {
                text.push_str(&format!("{sign}{hours:02}:{minutes:02}"));
                prop_assert_eq!(utc_epoch(&text), None, "{} isn't in UTC", text);
            }
        }
        Ok(())
    });
}

#[test]
fn a_clock_time_already_past_is_the_same_clock_time_on_the_next_day_across_a_dst_change() {
    in_zone("America/New_York", || {
        let at = |utc: &str| utc_epoch(utc).unwrap();

        // 10:00 EST on the day before clocks go forward, and 10:00 EDT on the day
        // before they go back: 9:00 is 9:00 tomorrow, in tomorrow's offset.
        for (now, tomorrow) in [
            (at("2026-03-07T15:00:00Z"), at("2026-03-08T13:00:00Z")),
            (at("2026-10-31T14:00:00Z"), at("2026-11-01T14:00:00Z")),
        ] {
            assert_eq!(next_local(9, 0, now), Some(tomorrow));
            assert_eq!(claude_reset("9am", now, None), Some(tomorrow));
            assert_eq!(codex_reset("9:00 AM.", now), Some(tomorrow));
        }
    });
}
