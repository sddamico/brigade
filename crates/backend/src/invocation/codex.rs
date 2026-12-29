//! How Codex runs, and how its JSON events are read.

use super::{
    HarnessLimit, LimitScope, Output, ParseFailure, Read, Reply, Request, clock_time, events, month_index, session_id,
    strings, to_come,
};
use crate::json;
use crate::time::{local_epoch, next_local};
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use std::path::Path;

/// The options for a model and an effort.
pub(super) fn on_model(model: &str, effort: Option<Effort>) -> Vec<String> {
    let mut args = strings(&["-m", model]);
    if let Some(effort) = effort {
        args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
    }
    args
}

/// The command line for a run, which writes its final message to
/// `last_message`. The prompt goes on stdin.
pub(super) fn args(req: &Request, last_message: &Path) -> Vec<String> {
    let mut args = strings(&["exec"]);
    args.extend(on_model(&req.resolved.model, req.effort));
    args.extend(strings(&[
        "-C",
        &req.cwd.to_string_lossy(),
        "--skip-git-repo-check",
        "--json",
        "-o",
        &last_message.to_string_lossy(),
    ]));
    if req.access == Access::ReadOnly {
        args.extend(strings(&["-s", "read-only"]));
    } else {
        args.push("--dangerously-bypass-approvals-and-sandbox".into());
    }
    args.extend_from_slice(&req.resolved.args);
    // exec's own flags only apply when they come before `resume`.
    if let Some(session) = req.resume {
        args.extend(strings(&["resume", session]));
    }
    args.push("-".into());
    args
}

/// Codex's JSON events. A run with an active goal goes on for a turn after
/// each one that leaves the goal unfinished, so the last turn decides how the
/// run ended and holds its reply.
pub(super) fn reply(output: &Output, now: u64) -> Read {
    let mut session = None;
    let mut completed = false;
    let mut failure = None;
    let mut last_agent_message = None;
    for v in events(&output.stdout) {
        match json::at(&v, &["type"]).as_str() {
            Some("thread.started") => session = session_id(json::at(&v, &["thread_id"])),
            Some("turn.started") => {
                completed = false;
                failure = None;
                last_agent_message = None;
            }
            Some("turn.completed") => completed = true,
            Some("turn.failed") => {
                failure = Some(
                    json::at(&v, &["error", "message"])
                        .as_str()
                        .unwrap_or("the turn failed")
                        .to_string(),
                )
            }
            Some("error") => failure = json::at(&v, &["message"]).as_str().map(String::from),
            // Item-level errors (a plugin's hook config failing to parse, say)
            // are warnings; the turn carries on.
            Some("item.completed") if json::at(&v, &["item", "type"]) == "agent_message" => {
                last_agent_message = json::at(&v, &["item", "text"]).as_str().map(String::from)
            }
            _ => {}
        }
    }
    if !completed {
        let failure = match failure {
            Some(message) => failed(message, now),
            None => ParseFailure::NoResult("Codex stopped before finishing the turn".to_string()),
        };
        return (Err(failure), session);
    }
    // Codex writes the file blank when the turn left no agent message, so
    // the stream decides whether there was a reply at all.
    let message = output
        .last_message
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .or(last_agent_message.as_deref());
    let result = match message {
        Some(message) => Ok(Reply {
            message: message.trim_end().to_string(),
        }),
        None => Err(ParseFailure::NoResult(
            "Codex finished the turn without a final message".to_string(),
        )),
    };
    (result, session)
}

/// What a failed turn's message says went wrong. Codex's JSON events carry
/// only the message, not the error's kind. A ChatGPT plan's usage limit covers
/// every model on it, unless Codex says which model it's for.
fn failed(message: String, now: u64) -> ParseFailure {
    if !message.contains("hit your usage limit") && !message.contains("429 Too Many Requests") {
        return ParseFailure::Reported(message);
    }
    let scope = if message.contains("usage limit for") {
        LimitScope::Model
    } else {
        LimitScope::Account
    };
    ParseFailure::Limited(HarnessLimit {
        scope,
        resets_at: to_come(reset(&message, now), now),
        message,
    })
}

/// Codex's "try again at Nov 28th, 2026 1:26 AM.", in local time. A reset
/// later the same day comes without the date ("try again at 1:26 AM."), which
/// is the next time that clock time comes round, at `now` or after.
fn reset(message: &str, now: u64) -> Option<u64> {
    let at = message.split("try again at ").nth(1)?;
    let words: Vec<&str> = at.split_whitespace().take(5).collect();
    if let [clock, meridiem, ..] = words.as_slice()
        && let Some((hour, minute)) = twelve_hour(clock, meridiem)
    {
        return next_local(hour, minute, now);
    }
    let [month, day, year, clock, meridiem] = words.as_slice() else {
        return None;
    };
    let month = month_index(month)?;
    let day: i32 = day
        .trim_end_matches(',')
        .trim_end_matches(|c: char| c.is_alphabetic())
        .parse()
        .ok()?;
    let year: i32 = year.parse().ok()?;
    let (hour, minute) = twelve_hour(clock, meridiem)?;
    local_epoch(year, month, day, hour, minute)
}

/// "1:26" and "AM." as a 24-hour (hour, minute).
fn twelve_hour(clock: &str, meridiem: &str) -> Option<(i32, i32)> {
    let (hour, minute) = clock.split_once(':')?;
    clock_time(hour, minute, meridiem.trim_end_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CODEX, NOW, has_pair, invocation, limit, output, parsed, route};
    use super::*;
    use crate::invocation::{READ_ONLY_NOTE, parse};
    use crate::time::local_time;

    #[test]
    fn codex_read_only_runs_in_the_read_only_sandbox() {
        let inv = invocation(&route(CODEX, "example-model"), Access::ReadOnly, None);
        assert!(has_pair(&inv.args, "-s", "read-only"));
        assert!(!inv.args.iter().any(|a| a.contains("bypass")));
        assert!(has_pair(&inv.args, "-c", "model_reasoning_effort=high"));
        assert!(inv.stdin.unwrap().starts_with(READ_ONLY_NOTE));
    }

    #[test]
    fn codex_write_bypasses_the_sandbox_and_sends_the_task_unchanged() {
        let inv = invocation(&route(CODEX, "example-model"), Access::Write, None);
        assert!(
            inv.args
                .contains(&"--dangerously-bypass-approvals-and-sandbox".to_string())
        );
        assert!(!inv.args.contains(&"-s".to_string()));
        assert_eq!(inv.stdin.as_deref(), Some("do it"));
    }

    #[test]
    fn codex_writes_its_final_message_to_a_file_in_the_run_dir() {
        let inv = invocation(&route(CODEX, "example-model"), Access::Write, None);
        let file = Path::new("/runs/r/last-message.txt");
        assert!(has_pair(&inv.args, "-o", &file.to_string_lossy()));
        assert_eq!(inv.last_message.as_deref(), Some(file));
    }

    #[test]
    fn codex_resume_comes_after_exec_flags_and_before_the_stdin_prompt() {
        let inv = invocation(&route(CODEX, "example-model"), Access::Write, Some("thread-1"));
        let n = inv.args.len();
        assert_eq!(&inv.args[n - 3..], ["resume", "thread-1", "-"]);
        let resume_at = n - 3;
        for flag in ["-m", "-C", "-o", "--json", "--dangerously-bypass-approvals-and-sandbox"] {
            let at = inv.args.iter().position(|a| a == flag).unwrap();
            assert!(at < resume_at, "{flag} must precede resume");
        }
    }

    #[test]
    fn parses_codex_and_ignores_item_errors() {
        let stdout = include_str!("../../../../tests/fixtures/codex/reply.stdout");
        let from_file = Output {
            last_message: Some("from file\n".into()),
            ..output(stdout)
        };
        let from_file = parse(&CODEX, &from_file, NOW, None);
        assert_eq!(
            (from_file.result, from_file.session.as_deref()),
            (
                Ok(Reply {
                    message: "from file".into()
                }),
                Some("codex-thread")
            )
        );
        assert_eq!(parsed(&CODEX, stdout).result.unwrap().message, "from stream");
    }

    #[test]
    fn codex_without_a_completed_turn_is_a_failure() {
        let out = include_str!("../../../../tests/fixtures/codex/error.stdout");
        assert_eq!(
            parsed(&CODEX, out).result,
            Err(ParseFailure::Reported("model not found".into()))
        );
    }

    /// The stream is what codex 0.179.0 printed when a goal's second turn hit
    /// a usage limit.
    #[test]
    fn a_codex_goal_ends_as_its_last_turn_did() {
        let limited = include_str!("../../../../tests/fixtures/codex/goal-limited.stdout");
        assert!(limit(&CODEX, limited).message.contains("hit your usage limit"));

        let (first_turn, _) = limited.rsplit_once("{\"type\":\"error\"").unwrap();
        assert_eq!(
            parsed(&CODEX, first_turn).result,
            Err(ParseFailure::NoResult("Codex stopped before finishing the turn".into()))
        );

        let finished = format!(
            "{first_turn}{}\n{}\n",
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"finished"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#
        );
        assert_eq!(parsed(&CODEX, &finished).result.unwrap().message, "finished");
    }

    #[test]
    fn a_codex_plan_limit_spans_the_account_and_a_per_model_limit_doesnt() {
        let plan = include_str!("../../../../tests/fixtures/codex/limited.stdout");
        assert_eq!(limit(&CODEX, plan).scope, LimitScope::Account);
        let one_model = include_str!("../../../../tests/fixtures/codex/model-limited.stdout");
        assert_eq!(limit(&CODEX, one_model).scope, LimitScope::Model);
    }

    #[test]
    fn reads_codexs_reset_time_as_local_time() {
        let message = "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 27th, 2026 12:09 AM.";
        let now = local_epoch(2026, 10, 26, 23, 0).unwrap();
        let at = reset(message, now).unwrap();
        assert_eq!(local_time(at).get(..16), Some("2026-11-27 00:09"));
        let pm = reset("try again at Mar 3rd, 2027 1:05 PM.", now).unwrap();
        assert_eq!(local_time(pm).get(..16), Some("2027-03-03 13:05"));
        assert_eq!(reset("You've hit your session limit · resets 1am", now), None);
        // Later the same day, Codex leaves the date out.
        let later = reset("purchase more credits or try again at 11:40 PM.", now).unwrap();
        assert_eq!(local_time(later).get(..16), Some("2026-11-26 23:40"));
        let tomorrow = reset("or try again at 1:26 AM.", now).unwrap();
        assert_eq!(local_time(tomorrow).get(..16), Some("2026-11-27 01:26"));
    }

    #[test]
    fn a_codex_limit_only_an_error_event_names_is_a_limit() {
        let stdout = r#"{"type":"turn.started"}
{"type":"error","message":"You've hit your usage limit."}"#;
        assert!(matches!(parsed(&CODEX, stdout).result, Err(ParseFailure::Limited(_))));
    }

    #[test]
    fn only_a_codex_agents_message_is_its_reply() {
        let stdout = r#"{"type":"turn.started"}
{"type":"item.completed","item":{"type":"agent_message","text":"the reply"}}
{"type":"item.completed","item":{"type":"reasoning","text":"a thought"}}
{"type":"turn.completed"}"#;
        assert_eq!(
            parsed(&CODEX, stdout).result,
            Ok(Reply {
                message: "the reply".into()
            })
        );
    }
}
