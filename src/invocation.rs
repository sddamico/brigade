//! How a run becomes a command line for its harness's CLI, and how that CLI's
//! output becomes a reply. Every harness quirk lives here: its flags, the files
//! it writes, where its output keeps the reply and session, and what its limit
//! messages say about the limit's scope and reset.

mod custom;

use crate::access::Access;
use crate::effort::Effort;
use crate::harness::{BuiltIn, Harness};
use crate::json;
use crate::time::{local_date, local_epoch, next_local};
use crate::vars::Resolved;
use crate::worktree::Worktree;
use clap::ValueEnum;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

/// Prepended to read-only tasks. Claude Code and agy keep their shell on a
/// read-only run, so the agent is told as well as restricted.
pub const READ_ONLY_NOTE: &str =
    "This is a read-only run: investigate and report back, but don't create, edit or delete files.\n\n";

const CLAUDE_EDIT_TOOLS: &str = "Edit,Write,NotebookEdit";
const AGY_READ_ONLY_SETTINGS: &str = r#"{"permissions":{"deny":["write_file(*)","edit_file(*)"]}}"#;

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
    let Resolved { model, args: extra, .. } = &req.resolved;
    let prompt = match (req.access, req.worktree) {
        (Access::ReadOnly, _) => format!("{READ_ONLY_NOTE}{}", req.task),
        (Access::Write, Some(worktree)) => format!("{}{}", worktree_note(worktree), req.task),
        (Access::Write, None) => req.task.to_string(),
    };
    let read_only = req.access == Access::ReadOnly;

    let mut args = Vec::new();
    let mut stdin = None;
    let mut last_message = None;
    let effort = req.effort.map(|e| e.as_str());
    match req.harness {
        Harness::Custom(harness) => {
            args.extend(custom::args(harness, &req, &prompt));
            args.extend_from_slice(extra);
            if !custom::prompt_in_args(harness) {
                stdin = Some(prompt);
            }
        }
        Harness::BuiltIn(BuiltIn::Claude) => {
            args.extend(strings(&["-p", "--model", model]));
            if let Some(effort) = effort {
                args.extend(strings(&["--effort", effort]));
            }
            args.extend(strings(&[
                "--output-format",
                "stream-json",
                "--verbose",
                "--dangerously-skip-permissions",
            ]));
            if read_only {
                args.extend(strings(&["--disallowedTools", CLAUDE_EDIT_TOOLS]));
            }
            if let Some(session) = req.resume {
                args.extend(strings(&["--resume", session]));
            }
            args.extend_from_slice(extra);
            stdin = Some(prompt);
        }
        Harness::BuiltIn(BuiltIn::Codex) => {
            let cwd = req.cwd.to_string_lossy();
            let file = run_dir.join("last-message.txt");
            args.extend(strings(&["exec", "-m", model]));
            if let Some(effort) = effort {
                args.extend(["-c".to_string(), format!("model_reasoning_effort={effort}")]);
            }
            args.extend(strings(&[
                "-C",
                &cwd,
                "--skip-git-repo-check",
                "--json",
                "-o",
                &file.to_string_lossy(),
            ]));
            if read_only {
                args.extend(strings(&["-s", "read-only"]));
            } else {
                args.push("--dangerously-bypass-approvals-and-sandbox".into());
            }
            args.extend_from_slice(extra);
            // exec's own flags only apply when they come before `resume`.
            if let Some(session) = req.resume {
                args.extend(strings(&["resume", session]));
            }
            args.push("-".into());
            stdin = Some(prompt);
            last_message = Some(file);
        }
        Harness::BuiltIn(BuiltIn::Agy) => {
            // agy has no stdin prompt, and a bare `-p <prompt>` is rejected when
            // the prompt starts with a dash.
            args.push(format!("--print={prompt}"));
            args.extend(strings(&["--model", model]));
            if let Some(effort) = effort {
                args.extend(strings(&["--effort", effort]));
            }
            args.extend(strings(&["--output-format", "json", "--dangerously-skip-permissions"]));
            if read_only {
                args.extend(strings(&["--settings", AGY_READ_ONLY_SETTINGS]));
            }
            if let Some(session) = req.resume {
                args.extend(strings(&["--conversation", session]));
            }
            args.extend_from_slice(extra);
        }
    }
    Invocation {
        program: req.harness.program().to_string(),
        args,
        env: req.resolved.env,
        cwd: req.cwd.to_path_buf(),
        stdin,
        last_message,
    }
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
pub fn read_output(invocation: &Invocation, stdout: &Path, stderr: &Path, succeeded: bool) -> Output {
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

/// What a model id names in its harness: the model, and the effort the id
/// picks when it picks one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelId<'a> {
    pub model: &'a str,
    pub effort: Option<Effort>,
}

/// agy lists each model once per effort (`gemini-helium-low` and so on)
/// beside the bare id the catalog names with `--effort`. Each is the one
/// model, whose usage runs out at every effort at once.
pub fn model_id<'a>(harness: &Harness, id: &'a str) -> ModelId<'a> {
    let suffixed = match harness {
        Harness::BuiltIn(BuiltIn::Agy) => Effort::value_variants().iter().find_map(|effort| {
            let model = id.strip_suffix(effort.as_str())?.strip_suffix('-')?;
            Some(ModelId {
                model,
                effort: Some(*effort),
            })
        }),
        Harness::BuiltIn(BuiltIn::Claude | BuiltIn::Codex) | Harness::Custom(_) => None,
    };
    suffixed.unwrap_or(ModelId {
        model: id,
        effort: None,
    })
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

/// Claude Code's status for a usage window.
#[derive(Clone, Debug, PartialEq)]
pub enum UsageStatus {
    Allowed,
    AllowedWarning,
    Rejected,
    Other(String),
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
    let usage = match harness {
        Harness::BuiltIn(BuiltIn::Claude) => claude_usage(&output.stdout),
        Harness::BuiltIn(BuiltIn::Codex | BuiltIn::Agy) | Harness::Custom(_) => None,
    };
    let limited = |message: String| {
        ParseFailure::Limited(HarnessLimit {
            scope: scope(harness, &message, usage.as_ref()),
            resets_at: resets_at(harness, &message, usage.as_ref(), now, zone),
            message,
        })
    };
    let (result, session) = match harness {
        Harness::Custom(harness) => custom::reply(harness, output, limited),
        Harness::BuiltIn(BuiltIn::Claude) => claude_reply(&output.stdout, limited),
        Harness::BuiltIn(BuiltIn::Codex) => codex_reply(output, limited),
        Harness::BuiltIn(BuiltIn::Agy) => agy_reply(output, limited),
    };
    Parsed { result, session, usage }
}

/// What a limit the harness hit holds back. Claude Code names the window it
/// hit: its five-hour and seven-day windows cover the whole account, and any
/// other is taken to be the model's own. A ChatGPT plan's usage limit covers
/// every model on it, unless Codex says which model it's for. Every other
/// harness's limit is taken to be the model's.
fn scope(harness: &Harness, message: &str, usage: Option<&RunUsage>) -> LimitScope {
    let spans_account = match harness {
        Harness::BuiltIn(BuiltIn::Claude) => usage.is_some_and(|usage| {
            usage.status == UsageStatus::Rejected
                && matches!(usage.window, Some(UsageWindow::FiveHour | UsageWindow::SevenDay))
        }),
        Harness::BuiltIn(BuiltIn::Codex) => !message.contains("usage limit for"),
        Harness::BuiltIn(BuiltIn::Agy) | Harness::Custom(_) => false,
    };
    if spans_account {
        LimitScope::Account
    } else {
        LimitScope::Model
    }
}

/// When a limit resets, as the harness tells it: Claude Code's rejected
/// window's time, or else the reset its message names, and Codex's "try again
/// at". A reset already past, as from a clock or time zone that differs from
/// the harness's, is no reset time at all.
fn resets_at(harness: &Harness, message: &str, usage: Option<&RunUsage>, now: u64, zone: Option<&str>) -> Option<u64> {
    let at = match harness {
        Harness::BuiltIn(BuiltIn::Claude) => usage
            .filter(|usage| usage.status == UsageStatus::Rejected)
            .and_then(|usage| usage.resets_at)
            .or_else(|| claude_reset(message.rsplit_once("resets ")?.1, now, zone)),
        Harness::BuiltIn(BuiltIn::Codex) => codex_reset(message, now),
        Harness::BuiltIn(BuiltIn::Agy) | Harness::Custom(_) => None,
    };
    at.filter(|at| *at > now)
}

/// Claude Code's stream-json, read for its final `result` event, which
/// carries what `--output-format json` would have printed.
fn claude_reply(stdout: &str, limited: impl Fn(String) -> ParseFailure) -> Read {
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
        let failure = if CLAUDE_LIMIT_ERRORS.iter().any(|kind| v["api_error"] == *kind) {
            limited(error)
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
const CLAUDE_LIMIT_ERRORS: [&str; 2] = ["rate_limit", "usage_limit_reached"];

/// Codex's JSON events. A run with an active goal goes on for a turn after
/// each one that leaves the goal unfinished, so the last turn decides how the
/// run ended and holds its reply.
fn codex_reply(output: &Output, limited: impl Fn(String) -> ParseFailure) -> Read {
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
            // Codex's JSON events carry only the message, not the error's kind.
            Some(failure) if failure.contains("hit your usage limit") || failure.contains("429 Too Many Requests") => {
                limited(failure)
            }
            Some(failure) => ParseFailure::Reported(failure),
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

fn agy_reply(output: &Output, limited: impl Fn(String) -> ParseFailure) -> Read {
    let Ok(v) = serde_json::from_str::<Value>(output.stdout.trim()) else {
        return (
            Err(ParseFailure::NoResult(
                "Antigravity didn't print a JSON result".to_string(),
            )),
            None,
        );
    };
    let session = session_id(json::at(&v, &["conversation_id"]));
    let status = json::at(&v, &["status"]).as_str().unwrap_or("no status");
    if status != "SUCCESS" {
        // agy's error JSON is only a message ("Your AI credits balance is too
        // low to continue."), so the AGY_ERROR line on stderr carries the
        // status; a transport error names it in the message instead.
        let error_text = json::at(&v, &["error"]).as_str().unwrap_or_default();
        let is_limit = agy_error(&output.stderr).is_some_and(|e| json::at(&e, &["status"]) == "RESOURCE_EXHAUSTED")
            || AGY_LIMIT_SIGNS.iter().any(|sign| error_text.contains(sign));
        let failure = match json::at(&v, &["error"]).as_str() {
            Some(error) if is_limit => limited(error.to_string()),
            Some(error) => ParseFailure::Reported(error.to_string()),
            None => ParseFailure::NoResult(format!("Antigravity ended with {status}")),
        };
        return (Err(failure), session);
    }
    let result = match json::at(&v, &["response"]).as_str() {
        Some(response) => Ok(Reply {
            message: response.trim_end().to_string(),
        }),
        None => Err(ParseFailure::NoResult(
            "Antigravity's result had no response".to_string(),
        )),
    };
    (result, session)
}

/// How agy's error message says a usage limit was hit when no AGY_ERROR line
/// came with it.
const AGY_LIMIT_SIGNS: [&str; 3] = [
    "RESOURCE_EXHAUSTED",
    "Resource has been exhausted",
    "exhausted your quota",
];

fn claude_usage(stdout: &str) -> Option<RunUsage> {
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

/// A harness's session id. agy names an empty conversation for a run that
/// failed before one started, such as one on a model it doesn't know, and
/// there is nothing to resume.
fn session_id(value: &Value) -> Option<String> {
    value.as_str().filter(|id| !id.is_empty()).map(String::from)
}

fn events(stdout: &str) -> impl Iterator<Item = Value> + '_ {
    stdout.lines().filter_map(|line| serde_json::from_str(line).ok())
}

/// The structured `AGY_ERROR: {...}` line agy prints on stderr when a turn
/// fails.
fn agy_error(stderr: &str) -> Option<Value> {
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("AGY_ERROR: "))
        .and_then(|json| serde_json::from_str(json).ok())
}

/// Codex's "try again at Nov 28th, 2026 1:26 AM.", in local time. A reset
/// later the same day comes without the date ("try again at 1:26 AM."), which
/// is the next time that clock time comes round, at `now` or after.
pub fn codex_reset(message: &str, now: u64) -> Option<u64> {
    let at = message.split("try again at ").nth(1)?;
    let words: Vec<&str> = at.split_whitespace().take(5).collect();
    if let [clock, meridiem, ..] = words.as_slice()
        && let Some((hour, minute)) = clock_time(clock, meridiem)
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
    let (hour, minute) = clock_time(clock, meridiem)?;
    local_epoch(year, month, day, hour, minute)
}

/// "1:26" and "AM." as a 24-hour (hour, minute).
fn clock_time(clock: &str, meridiem: &str) -> Option<(i32, i32)> {
    let (hour, minute) = clock.split_once(':')?;
    let (hour, minute): (i32, i32) = (hour.parse().ok()?, minute.parse().ok()?);
    match meridiem.trim_end_matches('.') {
        "AM" => Some((hour % 12, minute)),
        "PM" => Some(((hour % 12).saturating_add(12), minute)),
        _ => None,
    }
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
    let clock = clock.to_lowercase();
    let (time, meridiem) = clock.split_at_checked(clock.len().checked_sub(2)?)?;
    let (hour, minute) = match time.split_once(':') {
        Some((h, m)) => (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?),
        None => (time.parse::<i32>().ok()?, 0),
    };
    let hour = match meridiem {
        "am" => hour % 12,
        "pm" => (hour % 12).saturating_add(12),
        _ => return None,
    };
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
    use crate::custom::OutputSpec;
    use crate::custom::tests::{muse, pointers};
    use crate::time::{local_epoch_for_tests, local_time};

    /// Before every reset time the fixtures give.
    const NOW: u64 = 1_800_000_000;

    const CLAUDE: Harness = Harness::BuiltIn(BuiltIn::Claude);
    const CODEX: Harness = Harness::BuiltIn(BuiltIn::Codex);
    const AGY: Harness = Harness::BuiltIn(BuiltIn::Agy);

    struct Route {
        harness: Harness,
        model: String,
        args: Vec<String>,
    }

    fn route(harness: Harness, model: &str) -> Route {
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

    fn invocation(route: &Route, access: Access, resume: Option<&str>) -> Invocation {
        let req = Request {
            access,
            resume,
            ..base_request(route)
        };
        build(req, Path::new("/runs/r"))
    }

    fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    fn output(stdout: &str) -> Output {
        Output {
            stdout: stdout.to_string(),
            stderr: String::new(),
            last_message: None,
            succeeded: true,
        }
    }

    fn parsed(harness: &Harness, stdout: &str) -> Parsed {
        parse(harness, &output(stdout), NOW, None)
    }

    fn limit_at(harness: &Harness, stdout: &str, now: u64, zone: Option<&str>) -> HarnessLimit {
        match parse(harness, &output(stdout), now, zone).result {
            Err(ParseFailure::Limited(limit)) => limit,
            other => panic!("{harness}: expected a limit, got {other:?}"),
        }
    }

    fn limit(harness: &Harness, stdout: &str) -> HarnessLimit {
        limit_at(harness, stdout, NOW, None)
    }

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
    fn claude_read_only_removes_the_edit_tools_alongside_agent_args() {
        let mut a = route(CLAUDE, "example-model");
        a.args = vec!["--disallowedTools".into(), "WebSearch".into()];
        let inv = invocation(&a, Access::ReadOnly, Some("s-1"));
        assert!(has_pair(&inv.args, "--disallowedTools", CLAUDE_EDIT_TOOLS));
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
    fn agy_takes_the_prompt_in_the_print_flag_and_denies_writes_when_read_only() {
        let inv = invocation(&route(AGY, "example-model"), Access::ReadOnly, Some("c-1"));
        assert_eq!(inv.args[0], format!("--print={READ_ONLY_NOTE}do it"));
        assert!(has_pair(&inv.args, "--settings", AGY_READ_ONLY_SETTINGS));
        assert!(has_pair(&inv.args, "--conversation", "c-1"));
        assert!(has_pair(&inv.args, "--effort", "high"));
        assert_eq!(inv.stdin, None);

        let write = invocation(&route(AGY, "example-model"), Access::Write, None);
        assert!(!write.args.contains(&"--settings".to_string()));
    }

    #[test]
    fn an_agy_model_id_with_an_effort_suffix_names_the_bare_model_at_that_effort() {
        let named = |harness, id| {
            let ModelId { model, effort } = model_id(harness, id);
            (model, effort)
        };
        assert_eq!(
            named(&AGY, "claude-opus-5-5-low"),
            ("claude-opus-5-5", Some(Effort::Low))
        );
        assert_eq!(
            named(&AGY, "gemini-helium-xhigh"),
            ("gemini-helium", Some(Effort::Xhigh))
        );
        assert_eq!(named(&AGY, "gemini-helium"), ("gemini-helium", None));
        assert_eq!(
            named(&AGY, "gemini-pro-orchestrator"),
            ("gemini-pro-orchestrator", None)
        );
        assert_eq!(named(&CLAUDE, "example-model-high"), ("example-model-high", None));
    }

    #[test]
    fn a_claude_reply_keeps_the_answer_of_each_turn_background_work_started() {
        let both = parsed(&CLAUDE, include_str!("../tests/fixtures/claude/background-turn.stdout"));
        assert_eq!(
            both.result,
            Ok(Reply {
                message: "FIRST\n\nSECOND".into()
            })
        );
    }

    #[test]
    fn parses_claude_success_and_error() {
        let ok = parsed(&CLAUDE, include_str!("../tests/fixtures/claude/reply.stdout"));
        assert_eq!(
            (ok.result, ok.session.as_deref()),
            (
                Ok(Reply {
                    message: "claude reply".into()
                }),
                Some("claude-session")
            )
        );
        let err = include_str!("../tests/fixtures/claude/error.stdout");
        assert_eq!(
            parsed(&CLAUDE, err).result,
            Err(ParseFailure::Reported("Claude Code ended with error_max_turns".into()))
        );
    }

    #[test]
    fn a_claude_failure_with_no_result_text_reports_its_errors() {
        let failed = parsed(
            &CLAUDE,
            include_str!("../tests/fixtures/claude/error-during-execution.stdout"),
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
        let ok = parsed(&CLAUDE, include_str!("../tests/fixtures/claude/reply.stdout"));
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
    fn parses_codex_and_ignores_item_errors() {
        let stdout = include_str!("../tests/fixtures/codex/reply.stdout");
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
        let out = include_str!("../tests/fixtures/codex/error.stdout");
        assert_eq!(
            parsed(&CODEX, out).result,
            Err(ParseFailure::Reported("model not found".into()))
        );
    }

    /// The stream is what codex 0.179.0 printed when a goal's second turn hit
    /// a usage limit.
    #[test]
    fn a_codex_goal_ends_as_its_last_turn_did() {
        let limited = include_str!("../tests/fixtures/codex/goal-limited.stdout");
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
    fn parses_agy_success_and_error() {
        let ok = parsed(&AGY, include_str!("../tests/fixtures/agy/reply.stdout"));
        assert_eq!(
            (ok.result, ok.session.as_deref()),
            (
                Ok(Reply {
                    message: "agy reply".into()
                }),
                Some("agy-conversation")
            )
        );
        let err = include_str!("../tests/fixtures/agy/error.stdout");
        assert_eq!(
            parsed(&AGY, err).result,
            Err(ParseFailure::Reported("model not available".into()))
        );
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
        let claude = include_str!("../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            limit(&CLAUDE, claude).message,
            "You've hit your session limit · resets 1am (America/New_York)"
        );

        let codex = include_str!("../tests/fixtures/codex/limited.stdout");
        let codex_limit = "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 14th, 2030 7:50 AM.";
        assert_eq!(limit(&CODEX, codex).message, codex_limit);

        let agy = include_str!("../tests/fixtures/agy/limited.stdout");
        let agy_stderr = include_str!("../tests/fixtures/agy/limited.stderr");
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
    fn a_codex_plan_limit_spans_the_account_and_a_per_model_limit_doesnt() {
        let plan = include_str!("../tests/fixtures/codex/limited.stdout");
        assert_eq!(limit(&CODEX, plan).scope, LimitScope::Account);
        let one_model = include_str!("../tests/fixtures/codex/model-limited.stdout");
        assert_eq!(limit(&CODEX, one_model).scope, LimitScope::Model);
    }

    #[test]
    fn claudes_five_hour_and_seven_day_windows_span_the_account_and_its_other_windows_dont() {
        for (case, stdout, scope) in [
            (
                "five_hour",
                include_str!("../tests/fixtures/claude/limited.stdout"),
                LimitScope::Account,
            ),
            (
                "seven_day",
                include_str!("../tests/fixtures/claude/weekly-limited.stdout"),
                LimitScope::Account,
            ),
            (
                "a model's own window",
                include_str!("../tests/fixtures/claude/model-limited.stdout"),
                LimitScope::Model,
            ),
            (
                "no window named",
                include_str!("../tests/fixtures/claude/message-limited.stdout"),
                LimitScope::Model,
            ),
        ] {
            assert_eq!(limit(&CLAUDE, stdout).scope, scope, "{case}");
        }
    }

    #[test]
    fn a_reset_named_only_in_the_message_is_used_when_no_event_carries_one() {
        let codex = include_str!("../tests/fixtures/codex/limited.stdout");
        assert_eq!(
            limit(&CODEX, codex).resets_at,
            Some(local_epoch_for_tests(2030, 10, 14, 7, 50))
        );

        let zone = Some("America/New_York");
        let event = include_str!("../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            limit_at(&CLAUDE, event, NOW, zone).resets_at,
            Some(1_900_000_000),
            "the rejected window's time comes first"
        );
        let message_only = include_str!("../tests/fixtures/claude/message-limited.stdout");
        assert_eq!(
            limit_at(&CLAUDE, message_only, NOW, zone).resets_at,
            next_local(1, 0, NOW)
        );
    }

    #[test]
    fn a_reset_time_already_past_is_no_reset_time() {
        let claude = include_str!("../tests/fixtures/claude/limited.stdout");
        assert_eq!(
            limit_at(&CLAUDE, claude, 1_900_000_000, Some("America/New_York")).resets_at,
            None,
            "the window's own time is past, so its message's is no better"
        );
        let codex = include_str!("../tests/fixtures/codex/limited.stdout");
        let after = local_epoch_for_tests(2030, 10, 14, 7, 51);
        assert_eq!(limit_at(&CODEX, codex, after, None).resets_at, None);
    }

    #[test]
    fn a_failed_or_limited_run_still_reports_its_session() {
        let muse = Harness::Custom(Box::new(muse(OutputSpec::Json(pointers()))));
        for (harness, stdout, session) in [
            (
                &CLAUDE,
                include_str!("../tests/fixtures/claude/error.stdout"),
                "claude-session",
            ),
            (
                &CLAUDE,
                include_str!("../tests/fixtures/claude/cut-short.stdout"),
                "claude-session",
            ),
            (
                &CODEX,
                include_str!("../tests/fixtures/codex/limited.stdout"),
                "codex-thread",
            ),
            (
                &AGY,
                include_str!("../tests/fixtures/agy/error.stdout"),
                "agy-conversation",
            ),
            (
                &muse,
                include_str!("../tests/fixtures/muse-code/error.stdout"),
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
        let agy = include_str!("../tests/fixtures/agy/unknown-model.stdout");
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
                output(include_str!("../tests/fixtures/claude/no-reply.stdout")),
            ),
            (&CODEX, codex(include_str!("../tests/fixtures/codex/no-reply.stdout"))),
            (&AGY, output(include_str!("../tests/fixtures/agy/no-reply.stdout"))),
            (
                &muse,
                output(include_str!("../tests/fixtures/muse-code/no-reply.stdout")),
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
        let claude = include_str!("../tests/fixtures/claude/empty-reply.stdout");
        assert_eq!(parsed(&CLAUDE, claude).result, empty());
        let agy = include_str!("../tests/fixtures/agy/empty-reply.stdout");
        assert_eq!(parsed(&AGY, agy).result, empty());
        let codex = codex(include_str!("../tests/fixtures/codex/empty-reply.stdout"));
        assert_eq!(parse(&CODEX, &codex, NOW, None).result, empty());
        let custom = include_str!("../tests/fixtures/muse-code/empty-reply.stdout");
        assert_eq!(parsed(&muse, custom).result, empty());
    }

    #[test]
    fn reads_codexs_reset_time_as_local_time() {
        let message = "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at Nov 27th, 2026 12:09 AM.";
        let now = local_epoch_for_tests(2026, 10, 26, 23, 0);
        let at = codex_reset(message, now).unwrap();
        assert_eq!(local_time(at).get(..16), Some("2026-11-27 00:09"));
        let pm = codex_reset("try again at Mar 3rd, 2027 1:05 PM.", now).unwrap();
        assert_eq!(local_time(pm).get(..16), Some("2027-03-03 13:05"));
        assert_eq!(codex_reset("You've hit your session limit · resets 1am", now), None);
        // Later the same day, Codex leaves the date out.
        let later = codex_reset("purchase more credits or try again at 11:40 PM.", now).unwrap();
        assert_eq!(local_time(later).get(..16), Some("2026-11-26 23:40"));
        let tomorrow = codex_reset("or try again at 1:26 AM.", now).unwrap();
        assert_eq!(local_time(tomorrow).get(..16), Some("2026-11-27 01:26"));
    }

    #[test]
    fn reads_claudes_reset_times() {
        let now = local_epoch_for_tests(2026, 10, 27, 22, 0);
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
        let new_year = local_epoch_for_tests(2027, 0, 1, 0, 5);
        assert_eq!(
            local_time(claude_reset("Dec 31, 11pm", new_year, None).unwrap()).get(..16),
            Some("2026-12-31 23:00")
        );
        assert_eq!(claude_reset("soon…", now, None), None);
    }

    #[test]
    fn a_claude_reset_in_another_zone_isnt_read_as_this_ones() {
        let now = local_epoch_for_tests(2026, 10, 27, 22, 0);
        let zone = Some("America/New_York");
        assert!(claude_reset("1am (America/New_York)", now, zone).is_some());
        assert_eq!(claude_reset("1am (Mars/Olympus_Mons)", now, zone), None);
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
