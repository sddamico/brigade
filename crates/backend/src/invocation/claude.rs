//! How Claude Code runs, and how its stream-json is read.

use super::{
    HarnessLimit, LimitScope, ParseFailure, Read, Reply, Request, RunUsage, UsageWindow, clock_time, events,
    month_index, session_id, strings, to_come,
};
use crate::json;
use crate::time::{local_date, local_epoch, next_local};
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::limits::UsageStatus;
use serde_json::Value;

const EDIT_TOOLS: &str = "Edit,Write,NotebookEdit";

/// The options for a model and an effort.
pub(super) fn on_model(model: &str, effort: Option<Effort>) -> Vec<String> {
    let mut args = strings(&["--model", model]);
    if let Some(effort) = effort {
        args.extend(strings(&["--effort", effort.as_str()]));
    }
    args
}

/// The command line for a run. The prompt goes on stdin.
pub(super) fn args(req: &Request) -> Vec<String> {
    let mut args = strings(&["-p"]);
    args.extend(on_model(&req.resolved.model, req.effort));
    args.extend(strings(&[
        "--output-format",
        "stream-json",
        "--verbose",
        "--dangerously-skip-permissions",
    ]));
    if req.access == Access::ReadOnly {
        args.extend(strings(&["--disallowedTools", EDIT_TOOLS]));
    }
    if let Some(session) = req.resume {
        args.extend(strings(&["--resume", session]));
    }
    args.extend_from_slice(&req.resolved.args);
    args
}

/// Claude Code's stream-json, read for its final `result` event, which
/// carries what `--output-format json` would have printed.
pub(super) fn reply(stdout: &str, usage: Option<&RunUsage>, now: u64, zone: Option<&str>) -> Read {
    let events: Vec<Value> = events(stdout).collect();
    let result = events.iter().rfind(|v| v["type"] == "result");
    // A run cut short before its result named its session in earlier events.
    let session = result
        .into_iter()
        .chain(&events)
        .find_map(|v| session_id(&v["session_id"]));
    let Some(v) = result else {
        return (
            Err(ParseFailure::NoResult("Claude Code didn't print a result".to_string())),
            session,
        );
    };
    let reply = json::at(v, &["result"]).as_str();
    let subtype = json::at(v, &["subtype"]).as_str().unwrap_or("no result");
    if v["is_error"].as_bool() == Some(true) || subtype != "success" {
        // A run that fails before the model answers, such as one resuming a
        // session that doesn't exist, says why only in `errors`.
        let errors: Vec<&str> = v["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let error = match reply {
            Some(reply) if !reply.is_empty() => reply.to_string(),
            _ if !errors.is_empty() => errors.join("; "),
            _ => format!("Claude Code ended with {subtype}"),
        };
        let failure = if LIMIT_ERRORS.iter().any(|kind| v["api_error"] == *kind) {
            ParseFailure::Limited(limit(error, usage, now, zone))
        } else {
            ParseFailure::Reported(error)
        };
        return (Err(failure), session);
    }
    if reply.is_none() {
        return (
            Err(ParseFailure::NoResult("Claude Code's result had no reply".to_string())),
            session,
        );
    }
    // Background work that finishes after a turn starts another, and each
    // turn ends in a result of its own, so the reply is every turn's answer.
    let answers: Vec<&str> = events
        .iter()
        .filter(|v| v["type"] == "result" && v["subtype"] == "success" && v["is_error"] != true)
        .filter_map(|v| json::at(v, &["result"]).as_str())
        .filter(|answer| !answer.is_empty())
        .collect();
    let message = answers.join("\n\n");
    (Ok(Reply { message }), session)
}

/// The `api_error` a Claude Code result gives a usage limit: older versions'
/// name for it, and the one it has had since 2.1.339 or before.
const LIMIT_ERRORS: [&str; 2] = ["rate_limit", "usage_limit_reached"];

/// The limit an error for one is. Claude Code names the window it hit: its
/// five-hour and seven-day windows cover the whole account, and any other is
/// taken to be the model's own. It resets at the rejected window's time, or
/// else at the one its message names.
fn limit(message: String, usage: Option<&RunUsage>, now: u64, zone: Option<&str>) -> HarnessLimit {
    let rejected = usage.filter(|usage| usage.status == UsageStatus::Rejected);
    let scope = match rejected.and_then(|usage| usage.window.as_ref()) {
        Some(UsageWindow::FiveHour | UsageWindow::SevenDay) => LimitScope::Account,
        Some(UsageWindow::Other(_)) | None => LimitScope::Model,
    };
    let resets_at = rejected
        .and_then(|usage| usage.resets_at)
        .or_else(|| claude_reset(message.rsplit_once("resets ")?.1, now, zone));
    HarnessLimit {
        message,
        scope,
        resets_at: to_come(resets_at, now),
    }
}

/// The last word on the account's usage in the stream.
pub(super) fn usage(stdout: &str) -> Option<RunUsage> {
    let info = events(stdout)
        .filter(|v| v["type"] == "rate_limit_event")
        .last()?
        .get("rate_limit_info")?
        .clone();
    let window = json::at(&info, &["rateLimitType"]).as_str();
    let utilization = window.and_then(|w| json::at(&info, &["unifiedWindows", w, "utilization"]).as_f64());
    let status = match json::at(&info, &["status"]).as_str()? {
        "allowed" => UsageStatus::Allowed,
        "allowed_warning" => UsageStatus::AllowedWarning,
        "rejected" => UsageStatus::Rejected,
        other => UsageStatus::Other(other.to_string()),
    };
    let window = window.map(|window| match window {
        "five_hour" => UsageWindow::FiveHour,
        "seven_day" => UsageWindow::SevenDay,
        other => UsageWindow::Other(other.to_string()),
    });
    Some(RunUsage {
        status,
        window,
        utilization,
        resets_at: json::at(&info, &["resetsAt"]).as_u64(),
    })
}

/// When a Claude Code limit or `/usage` window resets: "Dec 2, 2am
/// (America/New_York)", or just "3:30pm (...)" for later today. The zone is
/// the machine's own, which is the one Claude Code reports in; `local_zone`
/// names it when known.
pub fn claude_reset(when: &str, now: u64, local_zone: Option<&str>) -> Option<u64> {
    let (when, zone) = match when.split_once(" (") {
        Some((when, zone)) => (when.trim(), zone.split(')').next()),
        None => (when.trim(), None),
    };
    // brigade reads times in this machine's zone; one given in another zone
    // would be off by the difference, so it isn't used.
    if let (Some(zone), Some(local)) = (zone, local_zone)
        && zone != local
    {
        return None;
    }
    let (date, clock) = match when.rsplit_once(", ") {
        Some((date, clock)) => (Some(date), clock),
        None => (None, when),
    };
    let clock = clock.to_uppercase();
    let (time, meridiem) = clock.split_at_checked(clock.len().checked_sub(2)?)?;
    let (hour, minute) = time.split_once(':').unwrap_or((time, "0"));
    let (hour, minute) = clock_time(hour, minute, meridiem)?;
    let Some(date) = date else {
        return next_local(hour, minute, now);
    };
    let (month, day) = date.split_once(' ')?;
    let (month, day) = (month_index(month)?, day.parse().ok()?);
    // Without a year, it's the one that puts the date closest to now: a reset
    // that has just passed isn't next year's.
    let (year, ..) = local_date(now);
    [year.checked_sub(1)?, year, year.checked_add(1)?]
        .into_iter()
        .filter_map(|year| local_epoch(year, month, day, hour, minute))
        .min_by_key(|at| at.abs_diff(now))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CLAUDE, has_pair, invocation, limit, parsed, route};
    use super::*;
    use crate::time::local_time;

    #[test]
    fn claude_read_only_removes_the_edit_tools_alongside_agent_args() {
        let mut a = route(CLAUDE, "example-model");
        a.args = vec!["--disallowedTools".into(), "WebSearch".into()];
        let inv = invocation(&a, Access::ReadOnly, Some("s-1"));
        assert!(has_pair(&inv.args, "--disallowedTools", EDIT_TOOLS));
        assert!(has_pair(&inv.args, "--disallowedTools", "WebSearch"));
        assert!(has_pair(&inv.args, "--resume", "s-1"));
        assert!(inv.stdin.unwrap().ends_with("do it"));
        assert_eq!(inv.last_message, None);
    }

    #[test]
    fn claude_write_keeps_the_edit_tools() {
        let inv = invocation(&route(CLAUDE, "example-model"), Access::Write, None);
        assert!(!inv.args.contains(&"--disallowedTools".to_string()));
    }

    #[test]
    fn a_claude_reply_keeps_the_answer_of_each_turn_background_work_started() {
        let both = parsed(
            &CLAUDE,
            include_str!("../../../../tests/fixtures/claude/background-turn.stdout"),
        );
        assert_eq!(
            both.result,
            Ok(Reply {
                message: "FIRST\n\nSECOND".into()
            })
        );
    }

    #[test]
    fn parses_claude_success_and_error() {
        let ok = parsed(&CLAUDE, include_str!("../../../../tests/fixtures/claude/reply.stdout"));
        assert_eq!(
            (ok.result, ok.session.as_deref()),
            (
                Ok(Reply {
                    message: "claude reply".into()
                }),
                Some("claude-session")
            )
        );
        let err = include_str!("../../../../tests/fixtures/claude/error.stdout");
        assert_eq!(
            parsed(&CLAUDE, err).result,
            Err(ParseFailure::Reported("Claude Code ended with error_max_turns".into()))
        );
    }

    #[test]
    fn a_claude_failure_with_no_result_text_reports_its_errors() {
        let failed = parsed(
            &CLAUDE,
            include_str!("../../../../tests/fixtures/claude/error-during-execution.stdout"),
        );
        assert_eq!(
            failed.result,
            Err(ParseFailure::Reported(
                "No conversation found with session ID: claude-session".into()
            ))
        );
    }

    #[test]
    fn claude_reports_its_usage_window_by_name() {
        let ok = parsed(&CLAUDE, include_str!("../../../../tests/fixtures/claude/reply.stdout"));
        assert_eq!(
            ok.usage,
            Some(RunUsage {
                status: UsageStatus::AllowedWarning,
                window: Some(UsageWindow::SevenDay),
                utilization: Some(0.82),
                resets_at: Some(1_900_000_000),
            })
        );
    }

    #[test]
    fn claudes_five_hour_and_seven_day_windows_span_the_account_and_its_other_windows_dont() {
        for (case, stdout, scope) in [
            (
                "five_hour",
                include_str!("../../../../tests/fixtures/claude/limited.stdout"),
                LimitScope::Account,
            ),
            (
                "seven_day",
                include_str!("../../../../tests/fixtures/claude/weekly-limited.stdout"),
                LimitScope::Account,
            ),
            (
                "a model's own window",
                include_str!("../../../../tests/fixtures/claude/model-limited.stdout"),
                LimitScope::Model,
            ),
            (
                "no window named",
                include_str!("../../../../tests/fixtures/claude/message-limited.stdout"),
                LimitScope::Model,
            ),
        ] {
            assert_eq!(limit(&CLAUDE, stdout).scope, scope, "{case}");
        }
    }

    #[test]
    fn reads_claudes_reset_times() {
        let now = local_epoch(2026, 10, 27, 22, 0).unwrap();
        assert_eq!(
            local_time(claude_reset("Dec 2, 2am", now, None).unwrap()).get(..16),
            Some("2026-12-02 02:00")
        );
        assert_eq!(
            local_time(claude_reset("3:30pm", now, None).unwrap()).get(..16),
            Some("2026-11-28 15:30")
        );
        assert_eq!(
            local_time(claude_reset("Jan 4, 9am", now, None).unwrap()).get(..16),
            Some("2027-01-04 09:00")
        );
        assert_eq!(
            local_time(claude_reset("Nov 27, 9pm", now, None).unwrap()).get(..16),
            Some("2026-11-27 21:00"),
            "an hour ago, not next year"
        );
        let new_year = local_epoch(2027, 0, 1, 0, 5).unwrap();
        assert_eq!(
            local_time(claude_reset("Dec 31, 11pm", new_year, None).unwrap()).get(..16),
            Some("2026-12-31 23:00")
        );
        assert_eq!(claude_reset("soon…", now, None), None);
    }

    #[test]
    fn a_claude_reset_in_another_zone_isnt_read_as_this_ones() {
        let now = local_epoch(2026, 10, 27, 22, 0).unwrap();
        let zone = Some("America/New_York");
        assert!(claude_reset("1am (America/New_York)", now, zone).is_some());
        assert_eq!(claude_reset("1am (Mars/Olympus_Mons)", now, zone), None);
    }
}
