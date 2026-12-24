//! How a custom harness runs: its command line filled from the roster's
//! templates, and its output read by the roster's output spec.

use super::{HarnessLimit, LimitScope, Output, ParseFailure, Read, Reply, Request};
use brigade_domain::access::Access;
use brigade_domain::custom::{CustomHarness, OutputSpec, fill, placeholders};
use serde_json::Value;

/// The harness's command line for a run.
pub(super) fn args(harness: &CustomHarness, req: &Request, prompt: &str) -> Vec<String> {
    let cwd = req.cwd.to_string_lossy();
    let effort = req.effort.map(|e| e.as_str()).unwrap_or_default();
    let values = [
        ("model", req.resolved.model.as_str()),
        ("prompt", prompt),
        ("cwd", &cwd),
        ("effort", effort),
        ("session", req.resume.unwrap_or_default()),
    ];
    let mut out: Vec<String> = harness.args.iter().map(|a| fill(a, &values)).collect();
    if req.effort.is_some() {
        out.extend(harness.effort_args.iter().map(|a| fill(a, &values)));
    }
    out.extend(
        match req.access {
            Access::ReadOnly => &harness.read_only_args,
            Access::Write => &harness.write_args,
        }
        .iter()
        .cloned(),
    );
    if req.resume.is_some() {
        out.extend(harness.resume_args.iter().map(|a| fill(a, &values)));
    }
    out.extend_from_slice(&req.resolved.args);
    out
}

/// Whether `{prompt}` puts the task in the command line, so none goes on stdin.
pub(super) fn prompt_in_args(harness: &CustomHarness) -> bool {
    harness.args.iter().any(|a| placeholders(a).contains(&"prompt"))
}

/// The reply or failure the harness's output spec finds, and the session at
/// its `session` pointer, whether or not the run succeeded.
pub(super) fn reply(harness: &CustomHarness, output: &Output) -> Read {
    let program = &harness.program;
    let signs = harness.output.limit_signs();
    let stderr = &output.stderr;
    // A CLI that dies on a limit often says so only on stderr, in any format.
    let no_result = |problem: String| match signs.iter().any(|s| stderr.contains(s.as_str())) {
        true => limited(stderr_line(stderr, signs)),
        false => ParseFailure::NoResult(problem),
    };
    let (pointers, events): (_, Vec<Value>) = match &harness.output {
        OutputSpec::Text { .. } if output.succeeded => {
            let message = output.stdout.trim_end().to_string();
            return (Ok(Reply { message }), None);
        }
        OutputSpec::Text { .. } => return (Err(no_result(format!("`{program}` failed"))), None),
        OutputSpec::Json(pointers) => match serde_json::from_str(output.stdout.trim()) {
            Ok(value) => (pointers, vec![value]),
            Err(_) => return (Err(no_result(format!("`{program}` didn't print a JSON result"))), None),
        },
        OutputSpec::Jsonl(pointers) => (
            pointers,
            output
                .stdout
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect(),
        ),
    };
    let last = |pointer: &str, read: fn(&Value) -> Option<String>| {
        events.iter().rev().find_map(|v| v.pointer(pointer).and_then(read))
    };
    let error = pointers.error.as_deref().and_then(|pointer| last(pointer, said));
    let result = match (error, last(&pointers.reply, text)) {
        (Some(error), _) if signs.iter().any(|s| error.contains(s) || stderr.contains(s)) => Err(limited(error)),
        (Some(error), _) => Err(ParseFailure::Reported(error)),
        (None, Some(message)) => Ok(Reply {
            message: message.trim_end().to_string(),
        }),
        (None, None) => Err(no_result(format!("`{program}` printed no reply at {}", pointers.reply))),
    };
    let session = pointers
        .session
        .as_deref()
        .and_then(|pointer| events.iter().find_map(|v| v.pointer(pointer).and_then(said)));
    (result, session)
}

/// The spec has nothing on what a limit covers or when it resets, so one is
/// taken to be the model's.
fn limited(message: String) -> ParseFailure {
    ParseFailure::Limited(HarnessLimit {
        message,
        scope: LimitScope::Model,
        resets_at: None,
    })
}

/// A JSON value as text; null and false say nothing. An empty string is a
/// reply, as a built-in harness's empty reply is.
fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Object(_) | Value::Array(_) => Some(value.to_string()),
        Value::Null | Value::Bool(_) => None,
    }
}

/// A JSON value as text, where an empty string says nothing: no error, no
/// session.
fn said(value: &Value) -> Option<String> {
    text(value).filter(|s| !s.is_empty())
}

/// The last stderr line with a limit sign in it, which says what the limit was.
fn stderr_line(stderr: &str, signs: &[String]) -> String {
    stderr
        .lines()
        .rev()
        .find(|line| signs.iter().any(|s| line.contains(s.as_str())))
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{muse, pointers};
    use super::*;
    use crate::invocation::{Parsed, parse};
    use brigade_domain::effort::Effort;
    use brigade_domain::harness::{BuiltIn, Harness};
    use brigade_domain::vars::Resolved;
    use std::path::Path;

    fn request(effort: Option<Effort>, access: Access, resume: Option<&str>) -> Request<'_> {
        Request {
            harness: &Harness::BuiltIn(BuiltIn::Agy),
            resolved: Resolved {
                model: "muse-2".into(),
                env: Vec::new(),
                args: Vec::new(),
            },
            effort,
            access,
            cwd: Path::new("/w"),
            resume,
            task: "do it",
            worktree: None,
        }
    }

    fn parsed(output: OutputSpec, stdout: &str, stderr: &str, succeeded: bool) -> Parsed {
        let output_of_run = Output {
            stdout: stdout.into(),
            stderr: stderr.into(),
            last_message: None,
            succeeded,
        };
        parse(&Harness::Custom(Box::new(muse(output))), &output_of_run, 0, None)
    }

    fn limited(message: &str) -> Result<Reply, ParseFailure> {
        Err(ParseFailure::Limited(HarnessLimit {
            message: message.into(),
            scope: LimitScope::Model,
            resets_at: None,
        }))
    }

    fn reply(message: &str) -> Result<Reply, ParseFailure> {
        Ok(Reply {
            message: message.into(),
        })
    }

    #[test]
    fn builds_the_command_line_from_the_templates() {
        let harness = muse(OutputSpec::Json(pointers()));
        let req = request(Some(Effort::High), Access::ReadOnly, Some("s-1"));
        assert_eq!(
            args(&harness, &req, "do it"),
            [
                "exec",
                "--model",
                "muse-2",
                "--effort=high",
                "--read-only",
                "--resume",
                "s-1"
            ]
        );
        assert!(!prompt_in_args(&harness));

        let mut by_arg = muse(OutputSpec::Json(pointers()));
        by_arg.args.push("--prompt={prompt}".into());
        let fresh = request(None, Access::Write, None);
        assert_eq!(
            args(&by_arg, &fresh, "do it"),
            ["exec", "--model", "muse-2", "--prompt=do it", "--yolo"]
        );
        assert!(prompt_in_args(&by_arg));
    }

    #[test]
    fn a_prompt_in_an_argument_keeps_braces_that_look_like_placeholders() {
        let mut harness = muse(OutputSpec::Json(pointers()));
        harness.args.push("--prompt={prompt}".into());
        let req = request(None, Access::Write, None);
        let line = args(&harness, &req, "print f\"{cwd} {session} {model}\"");
        assert_eq!(line[3], "--prompt=print f\"{cwd} {session} {model}\"");
    }

    #[test]
    fn reads_replies_errors_and_limits() {
        let json = || OutputSpec::Json(pointers());
        let done = parsed(json(), r#"{"result":"done\n","session_id":"s-1"}"#, "", true);
        assert_eq!((done.result, done.session.as_deref()), (reply("done"), Some("s-1")));
        assert_eq!(
            parsed(json(), r#"{"error":"you hit your usage limit"}"#, "", false).result,
            limited("you hit your usage limit")
        );
        assert_eq!(
            parsed(json(), r#"{"error":"bad model"}"#, "", false).result,
            Err(ParseFailure::Reported("bad model".into()))
        );
        assert!(matches!(
            parsed(json(), "not json", "", false).result,
            Err(ParseFailure::NoResult(_))
        ));

        let jsonl = || OutputSpec::Jsonl(pointers());
        let stream = "{\"session_id\":\"s-1\"}\n{\"result\":\"partial\"}\nnoise\n{\"result\":\"final\"}\n";
        let done = parsed(jsonl(), stream, "", true);
        assert_eq!((done.result, done.session.as_deref()), (reply("final"), Some("s-1")));

        assert_eq!(
            parsed(json(), "", "fatal: you hit your usage limit\n", false).result,
            limited("fatal: you hit your usage limit")
        );
        assert_eq!(
            parsed(jsonl(), "", "warming up\nyou hit your usage limit\n", false).result,
            limited("you hit your usage limit")
        );

        let text = || OutputSpec::Text {
            limit_signs: vec!["usage limit".into()],
        };
        assert_eq!(parsed(text(), "hello\n", "", true).result, reply("hello"));
        assert_eq!(
            parsed(text(), "", "warming up\nyou hit your usage limit\n", false).result,
            limited("you hit your usage limit")
        );
        assert!(matches!(
            parsed(text(), "half", "boom", false).result,
            Err(ParseFailure::NoResult(_))
        ));
    }
}
