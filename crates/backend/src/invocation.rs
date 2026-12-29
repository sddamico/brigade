//! How a run becomes a command line for its harness's CLI, and how that CLI's
//! output becomes a reply. Each harness has a module for its quirks: its flags,
//! where its output keeps the reply and session, and what its limit messages
//! say about the limit's scope and reset. What they share is here.

mod agy;
mod claude;
mod codex;
mod custom;

pub use claude::claude_reset;

use crate::worktree::Worktree;
use brigade_domain::access::Access;
use brigade_domain::effort::Effort;
use brigade_domain::harness::{BuiltIn, Harness};
use brigade_domain::limits::UsageStatus;
use brigade_domain::vars::Resolved;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

/// Prepended to read-only tasks. Claude Code and agy keep their shell on a
/// read-only run, so the agent is told as well as restricted.
const READ_ONLY_NOTE: &str =
    "This is a read-only run: investigate and report back, but don't create, edit or delete files.\n\n";

/// What a command line is made from: the route's harness, model, env and
/// args, and the run's choices.
pub struct Request<'a> {
    pub harness: &'a Harness,
    /// The run's model, and the route's env and args, with their variables expanded.
    pub resolved: Resolved,
    /// None leaves the effort to the harness's own default.
    pub effort: Option<Effort>,
    pub access: Access,
    pub cwd: &'a Path,
    pub resume: Option<&'a str>,
    pub task: &'a str,
    pub worktree: Option<&'a Worktree>,
}

#[derive(Debug, PartialEq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// The prompt, for a harness that reads it on stdin.
    pub stdin: Option<String>,
    /// The file the harness is asked to write its final message to.
    pub last_message: Option<PathBuf>,
}

/// The command line for one attempt. Files the harness is asked to write go
/// in `run_dir`.
pub fn build(req: Request, run_dir: &Path) -> Invocation {
    let prompt = match (req.access, req.worktree) {
        (Access::ReadOnly, _) => format!("{READ_ONLY_NOTE}{}", req.task),
        (Access::Write, Some(worktree)) => format!("{}{}", worktree_note(worktree), req.task),
        (Access::Write, None) => req.task.to_string(),
    };
    let (args, stdin, last_message) = match req.harness {
        Harness::Custom(harness) => {
            let args = custom::args(harness, &req, &prompt);
            (args, (!custom::prompt_in_args(harness)).then_some(prompt), None)
        }
        Harness::BuiltIn(BuiltIn::Claude) => (claude::args(&req), Some(prompt), None),
        Harness::BuiltIn(BuiltIn::Codex) => {
            let file = run_dir.join("last-message.txt");
            (codex::args(&req, &file), Some(prompt), Some(file))
        }
        Harness::BuiltIn(BuiltIn::Agy) => (agy::args(&req, &prompt), None, None),
    };
    Invocation {
        program: req.harness.program().to_string(),
        args,
        env: req.resolved.env,
        cwd: req.cwd.to_path_buf(),
        stdin,
        last_message,
    }
}

/// The arguments that open a harness as its own interactive CLI on a route.
/// The route's own come first: one of them may take every word up to the next
/// option, and would take the caller's prompt for its own if it came last.
pub(crate) fn interactive_args(harness: BuiltIn, resolved: &Resolved, effort: Option<Effort>) -> Vec<String> {
    let on_route = match harness {
        BuiltIn::Claude => claude::on_model(&resolved.model, effort),
        BuiltIn::Codex => codex::on_model(&resolved.model, effort),
        BuiltIn::Agy => agy::on_model(&resolved.model, effort),
    };
    resolved.args.iter().cloned().chain(on_route).collect()
}

/// Briefs often give paths in the user's checkout, and an agent that follows
/// them changes the checkout instead of its worktree.
fn worktree_note(worktree: &Worktree) -> String {
    let on = if worktree.off_branch {
        "but not checked out on its branch,"
    } else {
        "on branch"
    };
    format!(
        "You're working in a git worktree made for this task, at {} {on} {}. {} is the user's own \
         checkout of the same repo: don't run commands in it or change anything there, even where this task \
         gives paths in it. Every file is at the same place relative to the repo root here, so use this \
         worktree's copy.\n\n",
        worktree.path.display(),
        worktree.branch,
        worktree.checkout.display(),
    )
}

/// What one attempt of the harness left.
#[derive(Debug)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    /// The final message the harness wrote to the invocation's file, when it
    /// wrote one.
    pub last_message: Option<String>,
    pub succeeded: bool,
}

/// The attempt's output: its stdout and stderr, from their logs, and the files
/// the invocation asked the harness to write.
pub(crate) fn read_output(invocation: &Invocation, stdout: &Path, stderr: &Path, succeeded: bool) -> Output {
    Output {
        stdout: read_lossy(stdout).unwrap_or_default(),
        stderr: read_lossy(stderr).unwrap_or_default(),
        last_message: invocation.last_message.as_deref().and_then(read_lossy),
        succeeded,
    }
}

/// What a harness wrote to `file`. A byte that isn't UTF-8 becomes a
/// replacement character rather than costing the rest of the text.
fn read_lossy(file: &Path) -> Option<String> {
    let bytes = fs::read(file).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Everything an attempt's output shows.
#[derive(Debug, PartialEq)]
pub struct Parsed {
    pub result: Result<Reply, ParseFailure>,
    /// The session the harness reported, whether or not the attempt
    /// succeeded, so a failed or limited run's conversation can still be found.
    pub session: Option<String>,
    pub usage: Option<RunUsage>,
}

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub message: String,
}

#[derive(Debug, PartialEq)]
pub enum ParseFailure {
    /// The account the harness runs on is out of usage.
    Limited(HarnessLimit),
    /// The harness reported its own error, which already says what went wrong.
    Reported(String),
    /// The harness left no usable result; its stderr may explain why.
    NoResult(String),
}

/// A usage limit the harness hit, as its output tells it.
#[derive(Debug, PartialEq)]
pub struct HarnessLimit {
    /// The harness's message, which says when the limit resets when the
    /// harness says.
    pub message: String,
    pub scope: LimitScope,
    /// When the harness says the limit resets, if that's still to come.
    pub resets_at: Option<u64>,
}

/// What a limit the harness hit holds back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LimitScope {
    /// Every model on the account.
    Account,
    /// The model the run asked for.
    Model,
}

/// The harness's latest word on its account's usage. Only Claude Code reports
/// it with every run, in its stream's `rate_limit_event`.
#[derive(Clone, Debug, PartialEq)]
pub struct RunUsage {
    pub status: UsageStatus,
    /// The window the status is for.
    pub window: Option<UsageWindow>,
    /// How much of the window is used, from 0 to 1.
    pub utilization: Option<f64>,
    pub resets_at: Option<u64>,
}

/// A Claude Code usage window.
#[derive(Clone, Debug, PartialEq)]
pub enum UsageWindow {
    FiveHour,
    SevenDay,
    /// A window of its own, such as one model's weekly window.
    Other(String),
}

/// A reply or failure, and the session the harness named.
type Read = (Result<Reply, ParseFailure>, Option<String>);

/// Reads an attempt's output. Reset times are read against `now`, in `zone`,
/// the machine's.
pub fn parse(harness: &Harness, output: &Output, now: u64, zone: Option<&str>) -> Parsed {
    let ((result, session), usage) = match harness {
        Harness::Custom(harness) => (custom::reply(harness, output), None),
        Harness::BuiltIn(BuiltIn::Claude) => {
            let usage = claude::usage(&output.stdout);
            (claude::reply(&output.stdout, usage.as_ref(), now, zone), usage)
        }
        Harness::BuiltIn(BuiltIn::Codex) => (codex::reply(output, now), None),
        Harness::BuiltIn(BuiltIn::Agy) => (agy::reply(output), None),
    };
    Parsed { result, session, usage }
}

/// A reset still to come. One already past, as from a clock or time zone that
/// differs from the harness's, is no reset time at all.
fn to_come(at: Option<u64>, now: u64) -> Option<u64> {
    at.filter(|at| *at > now)
}

/// A harness's session id. agy names an empty conversation for a run that
/// failed before one started, such as one on a model it doesn't know, and
/// there is nothing to resume.
fn session_id(value: &Value) -> Option<String> {
    value.as_str().filter(|id| !id.is_empty()).map(String::from)
}

fn events(stdout: &str) -> impl Iterator<Item = Value> + '_ {
    stdout.lines().filter_map(|line| serde_json::from_str(line).ok())
}

/// A 12-hour clock time, `meridiem` being "AM" or "PM", as a 24-hour (hour,
/// minute).
fn clock_time(hour: &str, minute: &str, meridiem: &str) -> Option<(i32, i32)> {
    let (hour, minute): (i32, i32) = (hour.parse().ok()?, minute.parse().ok()?);
    match meridiem {
        "AM" => Some((hour % 12, minute)),
        "PM" => Some(((hour % 12).saturating_add(12), minute)),
        _ => None,
    }
}

fn month_index(name: &str) -> Option<i32> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    MONTHS
        .iter()
        .position(|m| name.starts_with(m))
        .and_then(|i| i32::try_from(i).ok())
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{local_epoch, next_local};
    use brigade_domain::custom::{CustomHarness, OutputSpec, Pointers};

    pub(super) fn pointers() -> Pointers {
        Pointers {
            reply: "/result".into(),
            session: Some("/session_id".into()),
            error: Some("/error".into()),
            limit_signs: vec!["usage limit".into()],
        }
    }

    /// A custom harness that prints its reply as `output` says.
    pub(super) fn muse(output: OutputSpec) -> CustomHarness {
        CustomHarness {
            name: "muse".into(),
            product: Some("Muse Code".into()),
            program: "muse-code".into(),
            args: vec!["exec".into(), "--model".into(), "{model}".into()],
            efforts: vec![Effort::Low, Effort::High],
            effort_args: vec!["--effort={effort}".into()],
            read_only_args: vec!["--read-only".into()],
            write_args: vec!["--yolo".into()],
            resume_args: vec!["--resume".into(), "{session}".into()],
            output,
            host: None,
        }
    }

    /// Before every reset time the fixtures give.
    pub(super) const NOW: u64 = 1_800_000_000;

    pub(super) const CLAUDE: Harness = Harness::BuiltIn(BuiltIn::Claude);
    pub(super) const CODEX: Harness = Harness::BuiltIn(BuiltIn::Codex);
    pub(super) const AGY: Harness = Harness::BuiltIn(BuiltIn::Agy);

    pub(super) struct Route {
        harness: Harness,
        model: String,
        pub(super) args: Vec<String>,
    }

    pub(super) fn route(harness: Harness, model: &str) -> Route {
        Route {
            harness,
            model: model.into(),
            args: Vec::new(),
        }
    }

    fn base_request(route: &Route) -> Request<'_> {
        Request {
            harness: &route.harness,
            resolved: Resolved {
                model: route.model.clone(),
                env: Vec::new(),
                args: route.args.clone(),
            },
            effort: Some(Effort::High),
            access: Access::ReadOnly,
            cwd: Path::new("/repo"),
            resume: None,
            task: "do it",
            worktree: None,
        }
    }

    pub(super) fn invocation(route: &Route, access: Access, resume: Option<&str>) -> Invocation {
        let req = Request {
            access,
            resume,
            ..base_request(route)
        };
        build(req, Path::new("/runs/r"))
    }

    pub(super) fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    pub(super) fn output(stdout: &str) -> Output {
        Output {
            stdout: stdout.to_string(),
            stderr: String::new(),
            last_message: None,
            succeeded: true,
        }
    }

    pub(super) fn parsed(harness: &Harness, stdout: &str) -> Parsed {
        parse(harness, &output(stdout), NOW, None)
    }

    fn limit_at(harness: &Harness, stdout: &str, now: u64, zone: Option<&str>) -> HarnessLimit {
        match parse(harness, &output(stdout), now, zone).result {
            Err(ParseFailure::Limited(limit)) => limit,
            other => panic!("{harness}: expected a limit, got {other:?}"),
        }
    }

    pub(super) fn limit(harness: &Harness, stdout: &str) -> HarnessLimit {
        limit_at(harness, stdout, NOW, None)
    }

    #[test]
    fn without_an_effort_no_harness_gets_an_effort_flag() {
        for harness in [CLAUDE, CODEX, AGY] {
            let a = route(harness.clone(), "override-model");
            let req = Request {
                effort: None,
                access: Access::Write,
                ..base_request(&a)
            };
            let inv = build(req, Path::new("/runs/r"));
            assert!(
                !inv.args
                    .iter()
                    .any(|arg| arg == "--effort" || arg.starts_with("model_reasoning_effort")),
                "{harness}: {:?}",
                inv.args
            );
            let flag = if harness == CODEX { "-m" } else { "--model" };
            assert!(has_pair(&inv.args, flag, "override-model"), "{harness}: {:?}", inv.args);
        }
    }

    /// The messages are the ones each CLI printed when it hit a real limit.
    #[test]
    fn usage_limits_are_told_apart_from_other_failures() {
        let claude = include_str!("../../../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            limit(&CLAUDE, claude).message,
            "You've hit your session limit · resets 1am (America/New_York)"
        );

        let codex = include_str!("../../../tests/fixtures/codex/limited.stdout");
        let codex_limit = "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 14th, 2030 7:50 AM.";
        assert_eq!(limit(&CODEX, codex).message, codex_limit);

        let agy = include_str!("../../../tests/fixtures/agy/limited.stdout");
        let agy_stderr = include_str!("../../../tests/fixtures/agy/limited.stderr");
        let with_status = Output {
            stderr: agy_stderr.into(),
            ..output(agy)
        };
        assert_eq!(
            parse(&AGY, &with_status, NOW, None).result,
            Err(ParseFailure::Limited(HarnessLimit {
                message: "Your AI credits balance is too low to continue.".into(),
                scope: LimitScope::Model,
                resets_at: None,
            }))
        );
        let without_status = Output {
            stderr: "error: Your AI credits balance is too low to continue.\n".into(),
            ..output(agy)
        };
        assert_eq!(
            parse(&AGY, &without_status, NOW, None).result,
            Err(ParseFailure::Reported(
                "Your AI credits balance is too low to continue.".into()
            ))
        );
    }

    #[test]
    fn a_reset_named_only_in_the_message_is_used_when_no_event_carries_one() {
        let codex = include_str!("../../../tests/fixtures/codex/limited.stdout");
        assert_eq!(
            limit(&CODEX, codex).resets_at,
            Some(local_epoch(2030, 10, 14, 7, 50).unwrap())
        );

        let zone = Some("America/New_York");
        let event = include_str!("../../../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            limit_at(&CLAUDE, event, NOW, zone).resets_at,
            Some(1_900_000_000),
            "the rejected window's time comes first"
        );
        let message_only = include_str!("../../../tests/fixtures/claude/message-limited.stdout");
        assert_eq!(
            limit_at(&CLAUDE, message_only, NOW, zone).resets_at,
            next_local(1, 0, NOW)
        );
    }

    #[test]
    fn a_reset_time_already_past_is_no_reset_time() {
        let claude = include_str!("../../../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            limit_at(&CLAUDE, claude, 1_900_000_000, Some("America/New_York")).resets_at,
            None,
            "the window's own time is past, so its message's is no better"
        );
        let codex = include_str!("../../../tests/fixtures/codex/limited.stdout");
        let after = local_epoch(2030, 10, 14, 7, 51).unwrap();
        assert_eq!(limit_at(&CODEX, codex, after, None).resets_at, None);
    }

    #[test]
    fn a_failed_or_limited_run_still_reports_its_session() {
        let muse = Harness::Custom(Box::new(muse(OutputSpec::Json(pointers()))));
        for (harness, stdout, session) in [
            (
                &CLAUDE,
                include_str!("../../../tests/fixtures/claude/error.stdout"),
                "claude-session",
            ),
            (
                &CLAUDE,
                include_str!("../../../tests/fixtures/claude/cut-short.stdout"),
                "claude-session",
            ),
            (
                &CODEX,
                include_str!("../../../tests/fixtures/codex/limited.stdout"),
                "codex-thread",
            ),
            (
                &AGY,
                include_str!("../../../tests/fixtures/agy/error.stdout"),
                "agy-conversation",
            ),
            (
                &muse,
                include_str!("../../../tests/fixtures/muse-code/error.stdout"),
                "muse-session",
            ),
        ] {
            let parsed = parse(
                harness,
                &Output {
                    succeeded: false,
                    ..output(stdout)
                },
                NOW,
                None,
            );
            assert!(parsed.result.is_err(), "{harness}: {stdout}");
            assert_eq!(parsed.session.as_deref(), Some(session), "{harness}: {stdout}");
        }
    }

    #[test]
    fn an_empty_session_id_is_no_session() {
        let agy = include_str!("../../../tests/fixtures/agy/unknown-model.stdout");
        let claude = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":""}"#;
        let codex = r#"{"type":"thread.started","thread_id":""}"#;
        for (harness, stdout) in [(&AGY, agy), (&CLAUDE, claude), (&CODEX, codex)] {
            let parsed = parse(
                harness,
                &Output {
                    succeeded: false,
                    ..output(stdout)
                },
                NOW,
                None,
            );
            assert!(parsed.result.is_err(), "{harness}: {stdout}");
            assert_eq!(parsed.session, None, "{harness}: {stdout}");
        }
    }

    #[test]
    fn a_successful_run_without_its_reply_field_is_no_result() {
        // Codex writes its final-message file blank when the turn left none.
        let codex = |stdout: &str| Output {
            last_message: Some(String::new()),
            ..output(stdout)
        };
        let muse = Harness::Custom(Box::new(muse(OutputSpec::Json(pointers()))));
        for (harness, output) in [
            (
                &CLAUDE,
                output(include_str!("../../../tests/fixtures/claude/no-reply.stdout")),
            ),
            (
                &CODEX,
                codex(include_str!("../../../tests/fixtures/codex/no-reply.stdout")),
            ),
            (
                &AGY,
                output(include_str!("../../../tests/fixtures/agy/no-reply.stdout")),
            ),
            (
                &muse,
                output(include_str!("../../../tests/fixtures/muse-code/no-reply.stdout")),
            ),
        ] {
            assert!(
                matches!(
                    parse(harness, &output, NOW, None).result,
                    Err(ParseFailure::NoResult(_))
                ),
                "{harness}: {output:?}"
            );
        }

        // An empty reply is still a reply.
        let empty = || Ok(Reply { message: String::new() });
        let claude = include_str!("../../../tests/fixtures/claude/empty-reply.stdout");
        assert_eq!(parsed(&CLAUDE, claude).result, empty());
        let agy = include_str!("../../../tests/fixtures/agy/empty-reply.stdout");
        assert_eq!(parsed(&AGY, agy).result, empty());
        let codex = codex(include_str!("../../../tests/fixtures/codex/empty-reply.stdout"));
        assert_eq!(parse(&CODEX, &codex, NOW, None).result, empty());
        let custom = include_str!("../../../tests/fixtures/muse-code/empty-reply.stdout");
        assert_eq!(parsed(&muse, custom).result, empty());
    }
}
